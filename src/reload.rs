//! Runtime configuration reload: prepare and publish one immutable runtime generation.
//!
//! Each request pins one generation containing all listener tables and upstream selectors/options.
//! Each TLS handshake independently pins a certificate snapshot. Requests on an existing
//! connection may therefore use a later generation than that connection's handshake.
//! Structural changes require a new process because their services are built at startup.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use arc_swap::{ArcSwap, ArcSwapOption};
use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;
use tokio::signal::unix::{SignalKind, signal};

use crate::config::Config;
use crate::router::SiteTable;

/// One atomic runtime snapshot. Requests and TLS handshakes independently pin a snapshot.
pub(crate) struct RuntimeGeneration {
    pub(crate) tables: Vec<Arc<SiteTable>>,
    pub(crate) pools: Arc<crate::pool::PoolGeneration>,
    pub(crate) certs: Arc<crate::tls::CertMap>,
}

/// One snapshot for management operations that combine listener routes and upstream health.
pub struct RuntimeSnapshot(Arc<RuntimeGeneration>);

impl RuntimeSnapshot {
    pub fn tables(&self) -> &[Arc<SiteTable>] {
        &self.0.tables
    }
    pub fn pools(&self) -> Vec<crate::pool::UpstreamStatus> {
        self.0.pools.status()
    }
}

/// Routing state one listener serves, swappable without touching its service.
pub struct ReloadableTable {
    /// The start-up table, held only until the first runtime generation is published.
    ///
    /// Once [`Reload::new`] has bound `runtime`, every read goes through that generation, so this
    /// slot is emptied ([`ReloadableTable::release_initial`]) instead of keeping the generation-zero
    /// table -- with its compiled `RouteTree`, every `Regex` and each `StaticSite`'s caches -- alive
    /// for the life of the process, one copy per listener. It is also the "two sources for one
    /// piece of state" hazard: a reader added later would silently get the stale one.
    swap: ArcSwapOption<SiteTable>,
    runtime: OnceLock<(Arc<ArcSwap<RuntimeGeneration>>, usize)>,
    listen_id: String,
    /// What this table is actually listening on. Like [`ReloadableTable::tls`] it is carried rather
    /// than looked up, and for the same reason: `listen[].addr` is in [`structural_parts`], so the
    /// socket cannot move under this table. The status view needs it to tell "the file says :8080"
    /// apart from "the socket on :80 is what is answering" -- which is the difference between an
    /// applied edit and one waiting for `orbweb run --upgrade`.
    addr: String,
    /// Whether this listener terminates TLS (`listen[].tls` is set). Carried on the table rather
    /// than looked up from a configuration, because the only reader is a status view; and it stays
    /// correct without refreshing, because `listen[].tls` is in [`structural_parts`] -- turning TLS
    /// on or off is an `--upgrade`, which builds new tables in a new process.
    tls: bool,
    /// Whether this listener offers HTTP/2 over ALPN (`listen[].tls.h2`). Carried and refreshed the
    /// same way as `tls`: `listen[]` is in [`structural_parts`], so changing it is an `--upgrade`,
    /// which builds new tables in a new process.
    h2: bool,
    /// Worker threads this listener's runtime was built with -- `Config::worker_shares`'s answer for
    /// this one. Reported so the status view shows the number that is actually running rather than
    /// recomputing it from the file, which is what a `listen[].threads` edit waiting for an
    /// `--upgrade` looks like: the file and the runtime disagree, and only one of them answers
    /// requests.
    threads: usize,
}

impl ReloadableTable {
    pub fn new(
        listen_id: String,
        addr: String,
        table: SiteTable,
        tls: bool,
        h2: bool,
        threads: usize,
    ) -> Self {
        ReloadableTable {
            swap: ArcSwapOption::from_pointee(table),
            runtime: OnceLock::new(),
            listen_id,
            addr,
            tls,
            h2,
            threads,
        }
    }

    /// Snapshot of this listener's table from the currently published generation.
    pub fn load(&self) -> Arc<SiteTable> {
        match self.runtime.get() {
            Some((runtime, index)) => Arc::clone(&runtime.load().tables[*index]),
            None => {
                let initial = self.swap.load();
                match &*initial {
                    Some(table) => Arc::clone(table),
                    // Only reachable between publishing a generation and binding it, which happens
                    // inside `Reload::new` before any service exists.
                    None => unreachable!("the start-up table outlives the unbound window"),
                }
            }
        }
    }

    /// The start-up table, for building the first runtime generation.
    fn initial_table(&self) -> Arc<SiteTable> {
        let initial = self.swap.load();
        match &*initial {
            Some(table) => Arc::clone(table),
            None => unreachable!("the start-up table is released only after the runtime is bound"),
        }
    }

    /// Drop the listener's own reference to the start-up table; the published generation owns it now.
    fn release_initial(&self) {
        self.swap.store(None);
    }

    pub(crate) fn generation(&self) -> Option<Arc<RuntimeGeneration>> {
        self.runtime.get().map(|(runtime, _)| runtime.load_full())
    }

    pub(crate) fn table_in<'a>(&self, generation: &'a RuntimeGeneration) -> &'a SiteTable {
        let (_, index) = self
            .runtime
            .get()
            .expect("listener runtime is initialized before serving");
        &generation.tables[*index]
    }

    pub fn site_count(&self) -> usize {
        self.load().site_count()
    }

    pub fn listen_id(&self) -> &str {
        &self.listen_id
    }

    pub fn addr(&self) -> &str {
        &self.addr
    }

    pub fn tls(&self) -> bool {
        self.tls
    }

    pub fn h2(&self) -> bool {
        self.h2
    }

    pub fn threads(&self) -> usize {
        self.threads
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
                // The two shutdown budgets: both are read when the process is built, so moving
                // either one needs the handover, not a reload.
                (s.grace_period, s.shutdown_drain),
                s.max_retries,
                // All three are read when the proxy services are built. Nested in one element because
                // this tuple is at the 12-element `Debug` arity limit already.
                (
                    s.upstream_keepalive_pool_size,
                    s.keepalive_requests,
                    s.keepalive_time,
                    // Both offload pairs are read when the services and their listeners are built.
                    (s.upstream_connect_offload, s.downstream_tls_offload,),
                    // The writer thread takes its flush interval when it is spawned.
                    s.log_flush,
                    (
                        s.downstream_header_timeout,
                        s.downstream_body_timeout,
                        s.downstream_write_timeout,
                        s.downstream_idle_timeout,
                    ),
                    // Both header caps are read when the proxy services are built and then live in
                    // each listener's transport (`src/main.rs:761`, `:796`): a 4 MiB -> 64 KiB edit
                    // that reports "no structural change" hands the old socket — and the old cap —
                    // to the new configuration, which is the one shape where a reload silently
                    // serves the value the operator just removed.
                    (&s.max_request_header_size, s.max_request_headers),
                ),
                // The watcher's interval is read when its service is built, so editing it is a
                // restart, not a reload: refuse it by name instead of reporting a success that
                // leaves the old interval polling on.
                s.watch_config,
                // Both caches are allocated once with the services, so their budgets belong with
                // the other settings that need `--upgrade`, not with the sites.
                (&s.cache, &s.file_cache),
            )
        ),
    )];
    // Named separately, so a reload that moves the CA says `server.auto_tls` rather than burying
    // it in a tuple of `server:` settings: the account, contact and state directory are resolved
    // when the `acme` service is built, and a reload cannot move them.
    parts.push(("server.auto_tls".to_string(), format!("{:?}", s.auto_tls)));
    // Same reason, named separately for the same reason: `AdminService` takes the address, the
    // token and the audit path once when the service is built, so rotating the admin token over
    // the API has to be refused rather than answered with a `200` that changes nothing.
    parts.push(("server.admin".to_string(), format!("{:?}", s.admin)));
    // 同一个理由:导出线程与它的队列、endpoint、采样比例都是起线程时读一次的。
    // 悄悄收下改动的结果是「reload 成功而采样比例还是旧的那个」—— 追东西的人最不想听到这句。
    parts.push(("server.trace".to_string(), format!("{:?}", s.trace)));
    for l in &cfg.listen {
        parts.push((
            format!("listen `{}`", l.id),
            // The read buffer belongs to the listener's transport, and the thread count to its
            // runtime, both built once.
            format!(
                "{:?}",
                (&l.addr, &l.tls, &l.connection_read_buffer, l.threads)
            ),
        ));
    }
    for (name, u) in &cfg.upstreams {
        // Only the parts a live pool cannot take. The pool set itself is covered by the entry's
        // name (an added or removed upstream shows as `(added)`/`(removed)`), the algorithm
        // because a different `BackendSelection` is a different service, and the health check
        // because that service owns the probe. Everything else in `upstreams:` — `servers:`,
        // weights, timeouts, TLS to the backend, retries, passive marking — is applied in place
        // by `Pools::apply`.
        let probe_options = u.health_check.as_ref().filter(|h| h.enabled).map(|_| {
            let ca_contents = u
                .ca_pem
                .as_ref()
                .map(|pem| openssl::sha::sha256(pem.as_bytes()));
            (
                u.verify_cert,
                &u.ca_file,
                ca_contents,
                &u.sni,
                u.connect_timeout,
                u.read_timeout,
                u.servers.first(),
            )
        });
        parts.push((
            format!("upstream `{name}`"),
            format!("{:?}", (&u.algorithm, &u.health_check, probe_options)),
        ));
    }
    parts
}

/// What the configuration files looked like: size and modification time of each file the running
/// configuration was built from. Size and mtime rather than contents because the poll runs
/// constantly while the files change rarely, and a reload re-reads them anyway. A missing file
/// gets a key no real file can have, so deleting one is a change too.
fn stat_key(paths: &[PathBuf]) -> Vec<(PathBuf, u64, i64)> {
    paths
        .iter()
        .map(|path| match std::fs::metadata(path) {
            Ok(meta) => {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|when| when.duration_since(UNIX_EPOCH).ok())
                    .map(|since| since.as_nanos() as i64)
                    .unwrap_or(i64::MIN);
                (path.clone(), meta.len(), mtime)
            }
            Err(_) => (path.clone(), u64::MAX, i64::MIN),
        })
        .collect()
}

/// The files a configuration came from: the entry file first, then the fragments it included. Also
/// what the last-good snapshot copies and what the watcher compares. `cfg.path` is dropped because
/// the Admin API parses its candidate text from a probe file next to the real one, and it is the
/// real file the watcher has to watch.
pub(crate) fn config_paths(cfg: &Config, entry: &Path) -> Vec<PathBuf> {
    let mut paths = vec![entry.to_path_buf()];
    paths.extend(cfg.files.iter().filter(|f| f.as_path() != entry).cloned());
    paths
}

/// What the watcher compares against: the files the running configuration was built from, and the
/// key taken from them at the moment it was applied.
///
/// The second half is what makes a fragment that has never been read a change at all. Size and mtime
/// see an edited file, and a deleted one (the sentinel key), but a new fragment has no entry in
/// `paths` to differ from, and `paths` itself only learns about it from an apply -- the very thing
/// that is waiting to happen. Re-expanding the `include:` entries is one `read_dir` per directory
/// per poll, and it sees the name appear.
#[derive(Debug)]
struct WatchState {
    paths: Vec<PathBuf>,
    key: Vec<(PathBuf, u64, i64)>,
    mime: Vec<PathBuf>,
    mime_key: Vec<(PathBuf, u64, i64)>,
    resources: Vec<PathBuf>,
    resource_key: Vec<(PathBuf, u64, i64)>,
    ca_mismatch: bool,
    /// The `include:` entries as the running configuration spells them, sorted.
    includes: Vec<PathBuf>,
    /// Each of those expanded against the disk as it looked when `key` was taken.
    listing: Vec<(PathBuf, Vec<PathBuf>)>,
}

impl WatchState {
    /// Take the disk as it stands: the fingerprint of every file this configuration came from, and
    /// the fragment list every `include:` entry currently reaches.
    fn taken(cfg: &Config, entry: &Path) -> WatchState {
        let paths = config_paths(cfg, entry);
        let includes = cfg.includes.clone();
        let listing = expand_includes(&includes);
        let mime: Vec<_> = mime_path(cfg, entry).into_iter().collect();
        let resources = snapshot_resources(cfg);
        let ca_mismatch = read_resources(&resources) != captured_resource_baseline(cfg, &resources);
        WatchState {
            key: stat_key(&paths),
            ca_mismatch,
            mime_key: stat_key(&mime),
            resource_key: stat_key(&resources),
            resources,
            mime,
            paths,
            includes,
            listing,
        }
    }

    /// The same question asked again of the same set: what to reset to when a change is forgiven or
    /// a rejected write moves a file under the state. The include entries carry over -- a
    /// configuration that was refused never brought new ones with it.
    fn retaken(&self) -> WatchState {
        WatchState {
            paths: self.paths.clone(),
            key: stat_key(&self.paths),
            mime: self.mime.clone(),
            mime_key: stat_key(&self.mime),
            resources: self.resources.clone(),
            resource_key: stat_key(&self.resources),
            ca_mismatch: false,
            includes: self.includes.clone(),
            listing: expand_includes(&self.includes),
        }
    }
}

/// Expand every `include:` entry against the disk: what each one contributes right now. A directory
/// that is not there yet expands to nothing, and to a list the moment it is -- which is the change
/// worth seeing.
fn expand_includes(includes: &[PathBuf]) -> Vec<(PathBuf, Vec<PathBuf>)> {
    includes
        .iter()
        .map(|entry| {
            (
                entry.clone(),
                crate::config::expand_include(entry).unwrap_or_default(),
            )
        })
        .collect()
}

/// A write to a configuration file that is not the entry file.
#[derive(Debug)]
pub enum EditError {
    /// The file could not be read or written; nothing moved.
    Io(String),
    /// The file already holds exactly this text: there is nothing to apply, and a version number
    /// for a change that changed nothing would only make the audit log harder to read.
    NoChange(String),
    /// The new text was refused, so the old text was written back — unless `restored` says it
    /// could not be, which leaves the file changed and the running configuration untouched.
    Refused { reject: Reject, restored: bool },
    /// The `If-Match` version had moved by the time this write held the apply lock. Nothing was
    /// written, so unlike [`Self::Refused`] there is no file to talk about.
    Stale(Reject),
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
    if changed.is_empty() && old != new {
        // Same entries with the same contents, in a different order. Only `listen:` is a list, and
        // the order is load-bearing there (the tables are zipped against it), so name it rather
        // than refuse with nothing to point at.
        changed.push("listen: order".to_string());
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
    /// The `If-Match` a write arrived with no longer described the configuration by the time the
    /// write held the apply lock: something else was applied in between (`pending_edit` false), or
    /// an edit made outside orbweb is sitting on the disk unapplied (true). The text sent may be
    /// perfectly good -- this is a `412` about *when* it was sent, not a `422` about its contents.
    Stale {
        /// The version to match against now.
        current: u64,
        /// Whether the version still matched and it was the files that moved.
        pending_edit: bool,
    },
}

impl Reject {
    /// One-line form for a log line or an API response.
    pub fn message(&self) -> String {
        match self {
            Reject::Invalid(errors) => errors.join("; "),
            Reject::Structural(changed) => format!(
                "{} changed; apply with `orbweb run --upgrade` on Linux or restart the service \
                 (a reload applies sites, backend membership and per-upstream options)",
                if changed.is_empty() {
                    "the configuration".to_string()
                } else {
                    changed.join(", ")
                }
            ),
            // The two sentences the Admin API answers a `412` with; `precondition` asks the same
            // question before the queue and builds its response out of these, so the answer cannot
            // depend on which of the two checks caught the write.
            Reject::Stale {
                current,
                pending_edit: true,
            } => format!(
                "the configuration files on disk changed since version {current} was applied, and \
                 that edit has not been applied yet: GET /config to read what is there now, \
                 POST /reload to apply it, or send `If-Match: *` to overwrite regardless"
            ),
            Reject::Stale {
                current,
                pending_edit: false,
            } => format!(
                "this write needs `If-Match` with the current version (now {current}); GET /config \
                 first, or send `If-Match: *` to overwrite regardless"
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
    /// What was written to the file but could not be applied, in [`Self::version`]'s name: the
    /// `changed_parts` names (`upstream \`probe\` (added)`). Empty means the write was applied,
    /// which is what every path except [`Applier::apply_or_stage`] does.
    pub staged: Vec<String>,
}

/// Where a change comes from: the file on disk, or text the Admin API is about to write to it.
#[derive(Debug)]
pub enum Source<'a> {
    /// Whatever the entry file and its fragments hold now: `SIGHUP`, `POST /reload`, the watcher.
    File,
    /// A configuration text that came in the request body: `PUT /config`.
    Text(&'a str),
    /// An Admin API edit of one of the configuration's own files (`PUT /sites/{name}`,
    /// `PUT /upstreams/{name}/servers`). The text goes through the file, but a person made the
    /// change over the API, and the audit log has to be able to tell that from an out-of-band edit.
    ApiEdit,
}

struct Candidate {
    text: String,
    config: Config,
}

/// The `If-Match` a write arrived with, as the Admin API read it off the header.
///
/// It is asked twice: once when the request comes in, and once when the write holds the apply lock
/// ([`Applier::stale`]). The first answer is only an optimisation -- a `SIGHUP`, a watcher poll or
/// another request's apply can spend a version while a write waits for that lock, and a check made
/// before the queue is a check-then-act on a number that has already moved by the time it acts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IfMatch {
    /// Write onto version `N` and nothing else.
    Version(u64),
    /// `If-Match: *`: the file may have moved, write it anyway.
    Any,
}

/// Everything a configuration change goes through: parse, validate, refuse structural changes,
/// build the tables, swap them, and record the version.
///
/// One `Applier` serves both reload paths — `SIGHUP` re-reads the entry file, the Admin API
/// writes a new text to it first — so a Web UI change and an edit-and-reload cannot drift apart
/// in what they accept.
/// One stable read of all editable files and its corresponding process version.
pub struct ConfigSnapshot {
    pub version: u64,
    pub files: Vec<(PathBuf, String)>,
    /// Disk differs from the accepted or staged generation; versioned writes will be rejected.
    pub pending: bool,
    /// Which editable files carry that difference. `GET /sites` reads it so an edit in one fragment
    /// marks the sites defined *there*, not every site the configuration knows: a whole-configuration
    /// flag would tell a browser that an untouched site went stale. A staged edit the process never
    /// applied (`fallback`) leaves no file to blame, and then every file counts as pending.
    pub pending_files: Vec<PathBuf>,
    /// MIME source and its bytes, or a missing default source. Not an editable YAML fragment.
    pub mime: Option<(PathBuf, Option<String>)>,
    /// CA files read from the same disk snapshot as the editable YAML.
    pub ca_files: Vec<(PathBuf, String)>,
    resources: Vec<(PathBuf, Result<[u8; 32], String>)>,
    includes: Vec<PathBuf>,
    listing: Vec<(PathBuf, Vec<PathBuf>)>,
}

struct EditBaseline {
    files: Vec<(PathBuf, Result<String, String>)>,
    mime: Option<(PathBuf, Result<Option<String>, String>)>,
    ca_paths: Vec<PathBuf>,
    resources: Vec<(PathBuf, Result<[u8; 32], String>)>,
    includes: Vec<PathBuf>,
    listing: Vec<(PathBuf, Vec<PathBuf>)>,
}

impl EditBaseline {
    fn taken(cfg: &Config, entry: &Path) -> Self {
        let paths = config_paths(cfg, entry);
        Self {
            files: read_edit_files(&paths),
            mime: read_mime(mime_path(cfg, entry).as_deref()),
            ca_paths: cfg
                .upstreams
                .values()
                .filter_map(|u| u.ca_file.clone())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
            resources: captured_resource_baseline(cfg, &snapshot_resources(cfg)),
            includes: cfg.includes.clone(),
            listing: expand_includes(&cfg.includes),
        }
    }
}

fn mime_path(cfg: &Config, entry: &Path) -> Option<PathBuf> {
    let name = cfg.server.mime_types.as_deref()?.trim();
    if name.is_empty() {
        return None;
    }
    let path = PathBuf::from(name);
    if path.is_absolute() {
        Some(path)
    } else {
        let parent = entry
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        Some(parent.join(path))
    }
}

fn read_mime(path: Option<&Path>) -> Option<(PathBuf, Result<Option<String>, String>)> {
    path.map(|path| {
        let content = match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        };
        (path.to_path_buf(), content)
    })
}

fn captured_resource_baseline(
    cfg: &Config,
    paths: &[PathBuf],
) -> Vec<(PathBuf, Result<[u8; 32], String>)> {
    let mut resources = read_resources(paths);
    for upstream in cfg.upstreams.values() {
        if let (Some(path), Some(pem)) = (&upstream.ca_file, &upstream.ca_pem)
            && let Some((_, digest)) = resources.iter_mut().find(|(resource, _)| resource == path)
        {
            *digest = Ok(openssl::sha::sha256(pem.as_bytes()));
        }
    }
    resources
}

fn read_resources(paths: &[PathBuf]) -> Vec<(PathBuf, Result<[u8; 32], String>)> {
    paths
        .iter()
        .map(|path| {
            (
                path.clone(),
                std::fs::read(path)
                    .map(|bytes| openssl::sha::sha256(&bytes))
                    .map_err(|e| format!("{}: {e}", path.display())),
            )
        })
        .collect()
}

fn read_edit_files(paths: &[PathBuf]) -> Vec<(PathBuf, Result<String, String>)> {
    paths
        .iter()
        .map(|path| {
            (
                path.clone(),
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display())),
            )
        })
        .collect()
}

pub struct Applier {
    path: PathBuf,
    editable: Mutex<EditBaseline>,
    tables: Vec<Arc<ReloadableTable>>,
    runtime: Arc<ArcSwap<RuntimeGeneration>>,
    /// Backend pools to move along with the tables. They outlive every reload; only the data
    /// they read changes.
    pools: Arc<crate::pool::Pools>,
    /// The SNI store, so `sites[].tls` can be re-filed when the configuration changes. Certificates
    /// a site points at are reloadable; the pair baked into a listener is not.
    certs: Arc<crate::tls::CertStore>,
    /// The access-log handles, reopened at the start of every apply: logrotate's `postrotate` step
    /// only sends `orbweb reload`, so the moved-away file has to be let go here or it keeps the old
    /// fd forever. Held rather than reached through a global, because the reloader is the one thing
    /// that has to touch it on every path — `SIGHUP`, the watcher and the Admin API.
    logs: Arc<crate::logging::LogFiles>,
    /// Structural fingerprint of the configuration now live.
    key: Mutex<Vec<(String, String)>>,
    /// Bumped on every accepted change; the Admin API's `ETag`.
    version: AtomicU64,
    /// Set while the process is running on the last-good snapshot instead of the entry file, and
    /// cleared by the first apply that succeeds afterwards. `/status` reports it so the page can say
    /// "what you are looking at on disk is not what is serving".
    fallback: Mutex<Option<PathBuf>>,
    /// Append-only log of accepted changes, for `server.admin.audit_log`.
    audit: Option<PathBuf>,
    /// The files the running configuration was built from, and what they looked like when it was
    /// applied. The watcher compares against this, which is also what stops a change the Admin API
    /// wrote itself from triggering a second reload.
    watch: Mutex<WatchState>,
    /// Whether the last attempt to apply a configuration succeeded, for `/metrics`: a scrape that
    /// only sees the version number cannot tell "nothing changed" from "everything is failing".
    last_apply_ok: AtomicBool,
    /// One `apply` at a time. `SIGHUP`, the watcher and the Admin API each get their own runtime,
    /// and an apply that read the file just before another one wrote it would otherwise swap its
    /// older tables in *after* the newer ones: the file ahead of the tables, the version advanced
    /// twice, both applies logged as a success, and with `watch_config: 0` nothing left to settle
    /// it.
    ///
    /// It is held across the whole apply -- read, parse, build every table, fsync -- so it is a
    /// `std::sync::Mutex` waited on by blocking-pool threads: every caller goes through
    /// `admin::blocking` now, which is what keeps a multi-second apply from parking a runtime thread
    /// that has a shutdown signal to watch. Checks take it no longer (`check_file_edit` substitutes
    /// the candidate in memory), so a `POST /check/site` cannot stand in a reload's way.
    apply_lock: Mutex<()>,
}

/// The last-good snapshot's directory: next to the entry file, named after it. A directory rather
/// than one file because a production configuration is split across files (`conf.d/…`), and restoring
/// only the entry would fail again on the very fragment that broke.
pub fn last_good_dir(entry: &Path) -> PathBuf {
    let mut name = entry
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("orbweb.yaml"));
    name.push(".last-good");
    entry.with_file_name(name)
}

/// Restrict old snapshots as well as the new generation before writing any secrets.
fn secure_snapshot_tree(root: &Path, dir: &Path, entry: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(format!(
            "{}: snapshot directory is not a real directory",
            dir.display()
        ));
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let sources: Option<Vec<PathBuf>> = std::fs::read(dir.join("manifest.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    for item in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let item = item.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = item.path();
        let meta =
            std::fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if meta.is_dir() {
            secure_snapshot_tree(root, &path, entry)?;
        } else if meta.is_file() {
            let mut mode = meta.permissions().mode() & 0o600;
            if let Some(sources) = &sources
                && let Some(index) = item
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<usize>().ok())
            {
                mode &= sources
                    .get(index)
                    .and_then(|source| std::fs::metadata(source).ok())
                    .map(|source| source.permissions().mode())
                    .unwrap_or(0o600);
            } else if sources.is_none()
                && let Ok(relative) = path.strip_prefix(root)
                && relative != Path::new("current")
                && !relative.components().next().is_some_and(|part| {
                    part.as_os_str()
                        .to_string_lossy()
                        .starts_with("generation-")
                })
            {
                let base = entry.parent().unwrap_or(Path::new("."));
                if let Ok(source) = std::fs::metadata(base.join(relative)) {
                    mode &= source.permissions().mode();
                }
            }
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// TLS inputs belong to the generation too: restoring a config against a later CA or key would
/// silently change the trust policy or certificate that was actually serving.
fn snapshot_resources(cfg: &Config) -> Vec<PathBuf> {
    let mut paths = std::collections::BTreeSet::new();
    for listener in &cfg.listen {
        if let Some(tls) = &listener.tls {
            paths.insert(tls.cert.clone());
            paths.insert(tls.key.clone());
        }
    }
    for site in &cfg.sites {
        if site.enabled
            && let Some(tls) = &site.tls
        {
            paths.insert(tls.cert.clone());
            paths.insert(tls.key.clone());
        }
    }
    for upstream in cfg.upstreams.values() {
        if let Some(path) = &upstream.ca_file {
            paths.insert(path.clone());
        }
    }
    paths.into_iter().collect()
}

/// Save the complete source set into a fresh private generation, then atomically publish its name.
/// Retired generations are kept: a concurrent fallback reader may still be using one.
#[cfg(test)]
pub fn write_last_good(entry: &Path, files: &[PathBuf]) -> Result<(), String> {
    write_last_good_impl(entry, files, None)
}

/// Publish only if the copied files still parse to the configuration actually prepared.
pub fn write_last_good_checked(
    entry: &Path,
    files: &[PathBuf],
    cfg: &Config,
) -> Result<(), String> {
    write_last_good_impl(entry, files, Some(cfg))
}

fn write_last_good_impl(
    entry: &Path,
    files: &[PathBuf],
    expected: Option<&Config>,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let loaded;
    let expected = match expected {
        Some(cfg) => cfg,
        None => {
            loaded = Config::load(entry).map_err(|e| e.join("; "))?;
            &loaded
        }
    };
    let mut snapshot_files = files.to_vec();
    if let Some(path) = &expected.mime.origin
        && !snapshot_files.contains(path)
    {
        snapshot_files.push(path.clone());
    }
    for path in snapshot_resources(expected) {
        if !snapshot_files.contains(&path) {
            snapshot_files.push(path);
        }
    }
    let files = snapshot_files.as_slice();
    static GENERATION: AtomicU64 = AtomicU64::new(1);
    let dir = last_good_dir(entry);
    match std::fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    secure_snapshot_tree(&dir, &dir, entry)?;
    if files.first().is_none_or(|path| path != entry) {
        return Err("snapshot is missing its entry file".into());
    }
    let (name, generation) = loop {
        let name = format!(
            "generation-{}-{}",
            std::process::id(),
            GENERATION.fetch_add(1, Ordering::Relaxed)
        );
        let generation = dir.join(&name);
        match std::fs::create_dir(&generation) {
            Ok(()) => break (name, generation),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", generation.display())),
        }
    };
    std::fs::set_permissions(&generation, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", generation.display()))?;
    if let Err(why) = fill_snapshot_generation(entry, &generation, files, expected) {
        // Nothing was published, so nothing is left behind either: the next write would walk and
        // chmod this directory, and whoever reads the snapshot directory cannot tell an abandoned
        // generation from a real one.
        let _ = std::fs::remove_dir_all(&generation);
        return Err(why);
    }
    write_atomic(&dir.join("current"), &name)?;
    std::fs::File::open(&dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| {
            format!(
                "{}: snapshot pointer was switched but could not be synced: {e}",
                dir.display()
            )
        })?;
    // Only now: until the pointer moved, the generation this one replaces is still what a reader
    // following `current` would open.
    prune_snapshot_generations(&dir, &name);
    Ok(())
}

/// Copy one generation's files in and check that reading them back gives the configuration we are
/// running. Only after this returns `Ok` may the generation be published.
fn fill_snapshot_generation(
    entry: &Path,
    generation: &Path,
    files: &[PathBuf],
    expected: &Config,
) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    for (index, path) in files.iter().enumerate() {
        let captured_ca = expected.upstreams.values().find_map(|upstream| {
            (upstream.ca_file.as_ref() == Some(path))
                .then_some(upstream.ca_pem.as_deref())
                .flatten()
        });
        let (source, mode) = match std::fs::File::open(path) {
            Ok(source) => {
                let mode = source
                    .metadata()
                    .map_err(|e| format!("{}: {e}", path.display()))?
                    .permissions()
                    .mode()
                    & 0o600;
                (Some(source), mode)
            }
            Err(e) if captured_ca.is_some() && e.kind() == std::io::ErrorKind::NotFound => {
                (None, 0o600)
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let destination = generation.join(index.to_string());
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&destination)
            .map_err(|e| format!("{}: {e}", destination.display()))?;
        if let Some(pem) = captured_ca {
            output
                .write_all(pem.as_bytes())
                .map_err(|e| format!("{}: {e}", destination.display()))?;
        } else {
            std::io::copy(
                &mut std::io::BufReader::new(source.expect("uncaptured source was opened")),
                &mut output,
            )
            .map_err(|e| format!("{}: {e}", destination.display()))?;
        }
        output
            .set_permissions(std::fs::Permissions::from_mode(mode))
            .and_then(|_| output.sync_all())
            .map_err(|e| format!("{}: {e}", destination.display()))?;
    }
    let manifest = generation.join("manifest.json");
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&manifest)
        .map_err(|e| format!("{}: {e}", manifest.display()))?;
    serde_json::to_writer(&mut output, files)
        .map_err(|e| format!("{}: {e}", manifest.display()))?;
    output
        .flush()
        .and_then(|_| output.sync_all())
        .map_err(|e| format!("{}: {e}", manifest.display()))?;
    std::fs::File::open(generation)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("{}: could not be synced: {e}", generation.display()))?;
    let mut copied =
        load_snapshot_generation(entry, generation, files).map_err(|e| e.join("; "))?;
    restore_original_resource_paths(&mut copied, generation, files);
    let identity = |cfg: &Config| {
        format!(
            "{:?}",
            (
                &cfg.server,
                &cfg.listen,
                &cfg.upstreams,
                &cfg.sites,
                &cfg.includes
            )
        )
    };
    if identity(&copied) != identity(expected) || copied.mime.as_ref() != expected.mime.as_ref() {
        return Err("configuration changed while preparing last-good snapshot".into());
    }
    Ok(())
}

/// How many generations a snapshot keeps: the published one and the one before it.
///
/// Nothing reads anything older -- `load_last_good` follows `current` -- yet every write walks the
/// whole snapshot tree to tighten permissions (`secure_snapshot_tree`), so an instance that reloads
/// often paid for its entire history on each reload and never got the inodes back. The previous
/// generation stays because it is the one `secure_snapshot_tree` tightens alongside the new one and
/// the one an operator diffs a surprise against, and two generations also cover a reader that read
/// `current` just before a switch.
const SNAPSHOT_GENERATIONS: usize = 2;

/// Drop generations beyond `SNAPSHOT_GENERATIONS`.
///
/// A generation another live process is still filling has to survive: `write_last_good_impl` writes
/// the directory first and publishes it last, so deleting it mid-write turns that process's own
/// read-back check into a failure. The directory name carries its writer's pid, so a foreign pid that
/// is still around is left alone; our own pid means us, and here we are between writes -- the applier
/// holds `apply_lock` around every call, and a `--upgrade` successor publishes its first snapshot
/// before the predecessor is signalled.
fn prune_snapshot_generations(dir: &Path, published: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // `None` is a directory whose mtime cannot be read: it sorts as the newest of the lot, so an
    // unreadable timestamp can never be the reason a generation gets deleted.
    let mut others: Vec<(Option<std::time::SystemTime>, PathBuf)> = Vec::new();
    for item in entries.flatten() {
        let path = item.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name == published || !name.starts_with("generation-") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        others.push((meta.modified().ok(), path));
    }
    // A generation whose writer died before it wrote `manifest.json` can never be read back: the
    // manifest is the last thing `fill_snapshot_generation` writes, after every payload file. Clear
    // those out *before* the budget below, or a half-written directory -- always newer than the
    // last complete one, since it was created after it -- takes the reserved slot from the very
    // generation a reader that just read the old `current` still needs, and then sits in the tree
    // forever, walked and chmod'ed by every write that follows.
    others.retain(|(_, path)| {
        if path.join("manifest.json").is_file()
            || path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(generation_writer_alive)
        {
            return true;
        }
        if let Err(why) = std::fs::remove_dir_all(path) {
            log::warn!("last-good snapshot: keeping {}: {why}", path.display());
        }
        false
    });
    // `published` is already out of the list, so the remaining budget is one less.
    if others.len() < SNAPSHOT_GENERATIONS {
        return;
    }
    // Newest first. Ties break on the name: two applies inside the same second on a filesystem
    // with whole-second mtimes would otherwise be pruned in `read_dir` order, which decides --
    // arbitrarily -- which of the two keeps the reserved slot.
    others.sort_by(|(a, a_path), (b, b_path)| {
        a.is_some()
            .cmp(&b.is_some())
            .then(b.cmp(a))
            .then_with(|| a_path.cmp(b_path))
    });
    for (_, path) in others.iter().skip(SNAPSHOT_GENERATIONS - 1) {
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(generation_writer_alive)
        {
            continue;
        }
        if let Err(why) = std::fs::remove_dir_all(path) {
            // The snapshot is published and usable; one leftover directory is not a reason to tell
            // the operator that applying the configuration failed.
            log::warn!("last-good snapshot: keeping {}: {why}", path.display());
        }
    }
}

/// Is the process named by this generation still running? Anything we cannot read counts as alive:
/// keeping a directory one cycle longer costs disk, deleting a live writer's work costs an apply.
fn generation_writer_alive(name: &str) -> bool {
    let Some(pid) = name
        .strip_prefix("generation-")
        .and_then(|rest| rest.split('-').next())
        .and_then(|text| text.parse::<i32>().ok())
    else {
        return true;
    };
    if pid as u32 == std::process::id() {
        return false;
    }
    // SAFETY: signal 0 performs the existence and permission check without delivering anything.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    // EPERM says "such a process exists, you may not signal it" -- alive for what this decides.
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}
/// Load only from one published generation. Include expansion is still done by the configuration
/// loader; if disk no longer has the same include topology, fail rather than silently mixing files.
pub fn load_last_good(entry: &Path) -> Result<Config, Vec<String>> {
    let dir = last_good_dir(entry);
    let name = std::fs::read_to_string(dir.join("current"))
        .map_err(|e| vec![format!("{}: no complete snapshot: {e}", dir.display())])?;
    if !name.starts_with("generation-") || name.contains('/') || name.contains('\\') {
        return Err(vec![format!(
            "{}: invalid snapshot generation",
            dir.display()
        )]);
    }
    let generation = dir.join(name);
    let manifest = std::fs::read(generation.join("manifest.json"))
        .map_err(|e| vec![format!("{}: {e}", generation.display())])?;
    let files: Vec<PathBuf> = serde_json::from_slice(&manifest).map_err(|e| {
        vec![format!(
            "{}: invalid snapshot manifest: {e}",
            generation.display()
        )]
    })?;
    if files.first().is_none_or(|path| path != entry) {
        return Err(vec![format!(
            "{}: snapshot entry mismatch",
            generation.display()
        )]);
    }
    load_snapshot_generation(entry, &generation, &files)
}

fn restore_original_resource_paths(cfg: &mut Config, generation: &Path, files: &[PathBuf]) {
    let original = |path: &mut PathBuf| {
        if let Some((index, _)) = files
            .iter()
            .enumerate()
            .find(|(index, _)| generation.join(index.to_string()) == *path)
        {
            *path = files[index].clone();
        }
    };
    for listener in &mut cfg.listen {
        if let Some(tls) = &mut listener.tls {
            original(&mut tls.cert);
            original(&mut tls.key);
        }
    }
    for site in &mut cfg.sites {
        if site.enabled
            && let Some(tls) = &mut site.tls
        {
            original(&mut tls.cert);
            original(&mut tls.key);
        }
    }
    for upstream in cfg.upstreams.values_mut() {
        if let Some(path) = &mut upstream.ca_file {
            original(path);
        }
    }
}

fn load_snapshot_generation(
    entry: &Path,
    generation: &Path,
    files: &[PathBuf],
) -> Result<Config, Vec<String>> {
    Config::load_with_mapped(
        entry,
        &|file| {
            let index = files.iter().position(|path| path == file).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "file absent from snapshot")
            })?;
            std::fs::read_to_string(generation.join(index.to_string()))
        },
        &|cfg| {
            // Check the manifest while every path still has its original spelling. A new, deleted,
            // or redirected include cannot silently change the configuration being recovered.
            let mut expected_files = cfg.files.clone();
            if let Some(path) = &cfg.mime.origin
                && !expected_files.contains(path)
            {
                expected_files.push(path.clone());
            }
            let resources = snapshot_resources(cfg);
            for path in &resources {
                if !expected_files.contains(path) {
                    expected_files.push(path.clone());
                }
            }
            if expected_files.as_slice() != files {
                return Err(vec![format!(
                    "{}: snapshot include topology changed on disk",
                    generation.display()
                )]);
            }
            // An incomplete generation is never handed to semantic validation, even for site
            // certificates, whose source-path existence is normally checked only at installation.
            for path in &resources {
                let index = files
                    .iter()
                    .position(|file| file == path)
                    .expect("resource listed above");
                let saved = generation.join(index.to_string());
                let file = std::fs::File::open(&saved)
                    .map_err(|e| vec![format!("{}: {e}", saved.display())])?;
                if !file
                    .metadata()
                    .map_err(|e| vec![format!("{}: {e}", saved.display())])?
                    .is_file()
                {
                    return Err(vec![format!(
                        "{}: snapshot resource is not a file",
                        saved.display()
                    )]);
                }
            }
            let saved = |path: &mut PathBuf| {
                let index = files
                    .iter()
                    .position(|file| file == path)
                    .expect("resource listed above");
                *path = generation.join(index.to_string());
            };
            for listener in &mut cfg.listen {
                if let Some(tls) = &mut listener.tls {
                    saved(&mut tls.cert);
                    saved(&mut tls.key);
                }
            }
            for site in &mut cfg.sites {
                if site.enabled
                    && let Some(tls) = &mut site.tls
                {
                    saved(&mut tls.cert);
                    saved(&mut tls.key);
                }
            }
            for upstream in cfg.upstreams.values_mut() {
                if let Some(path) = &mut upstream.ca_file {
                    saved(path);
                }
            }
            Ok(())
        },
    )
}

impl Applier {
    pub fn new(
        path: PathBuf,
        tables: Vec<Arc<ReloadableTable>>,
        pools: Arc<crate::pool::Pools>,
        certs: Arc<crate::tls::CertStore>,
        logs: Arc<crate::logging::LogFiles>,
        cfg: &Config,
        audit: Option<PathBuf>,
    ) -> Arc<Self> {
        let seen = WatchState::taken(cfg, &path);
        let editable = EditBaseline::taken(cfg, &path);
        let runtime = Arc::new(ArcSwap::from_pointee(RuntimeGeneration {
            tables: tables.iter().map(|table| table.initial_table()).collect(),
            pools: pools.generation(),
            certs: certs.snapshot(),
        }));
        for (index, table) in tables.iter().enumerate() {
            assert!(
                table.runtime.set((Arc::clone(&runtime), index)).is_ok(),
                "listener already bound to a runtime"
            );
        }
        // Only let go once every listener is bound: until then `load` still falls back to the
        // start-up table, and after this nothing but the published generation holds it.
        for table in &tables {
            table.release_initial();
        }
        pools.bind_runtime(Arc::clone(&runtime));
        certs.bind_runtime(Arc::clone(&runtime));
        Arc::new(Applier {
            path,
            editable: Mutex::new(editable),
            tables,
            runtime,
            logs,
            pools,
            certs,
            key: Mutex::new(structural_parts(cfg)),
            version: AtomicU64::new(1),
            fallback: Mutex::new(None),
            audit,
            watch: Mutex::new(seen),
            apply_lock: Mutex::new(()),
            // The configuration that is running applied successfully, or the process would not
            // have started.
            last_apply_ok: AtomicBool::new(true),
        })
    }

    fn watch_state(&self) -> WatchState {
        let state = self
            .watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        WatchState {
            paths: state.paths.clone(),
            key: state.key.clone(),
            mime: state.mime.clone(),
            mime_key: state.mime_key.clone(),
            resources: state.resources.clone(),
            resource_key: state.resource_key.clone(),
            ca_mismatch: state.ca_mismatch,
            includes: state.includes.clone(),
            listing: state.listing.clone(),
        }
    }

    fn set_watch_state(&self, state: WatchState) {
        *self
            .watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = state;
    }

    /// Every file the running configuration was built from: the entry file first, then the
    /// fragments an `include:` pulled in. The Admin API uses this to find which file defines the
    /// site or upstream it is being asked to edit.
    pub fn files(&self) -> Vec<PathBuf> {
        self.watch_state().paths
    }

    /// Has anything the running configuration came from changed on disk since it was applied? An
    /// edited file answers through the fingerprint; a fragment that just appeared, through the
    /// expansion of the `include:` entries, which is the only thing that can see a file no load has
    /// ever read.
    pub fn config_changed(&self) -> bool {
        let state = self.watch_state();
        state.ca_mismatch
            || stat_key(&state.paths) != state.key
            || stat_key(&state.mime) != state.mime_key
            || stat_key(&state.resources) != state.resource_key
            || expand_includes(&state.includes) != state.listing
    }

    /// The directories the watch has to see into: the ones holding the files this configuration came
    /// from, and the directories an `include:` names. A fragment nobody has read yet has no entry in
    /// [`Self::files`] to name the directory it arrived in, which is why the second half is here.
    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        let state = self.watch_state();
        let mut dirs = crate::fswatch::directories(&state.paths);
        dirs.extend(crate::fswatch::directories(&state.mime));
        dirs.extend(crate::fswatch::directories(&state.resources));
        dirs.extend(
            state
                .includes
                .iter()
                .filter(|entry| entry.is_dir())
                .cloned(),
        );
        // An `include:` entry is absolute while the file list is spelled the way `-c` was given, so
        // the usual relative invocation names one directory twice in two spellings. Arming it twice
        // is harmless to the kernel but wrong in the line that tells the operator how many
        // directories are watched, and this list is compared against what is armed on every poll.
        let mut seen = std::collections::HashSet::new();
        dirs.retain(|dir| seen.insert(dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())));
        dirs
    }

    /// Validate "this file would hold this text" without applying anything and without writing
    /// anything: the walk over the entry file and its fragments runs against the real files with
    /// this one's text substituted in memory ([`Config::load_with`]), which is the same
    /// configuration [`Self::apply_file_edit`] would end up applying.
    ///
    /// It used to put the candidate on disk, read everything back and put the original back. That
    /// bought two things nobody wanted: the apply lock was held across a parse, a full table build
    /// and two fsyncs, so a check could delay a reload; and the restore re-baselined the watcher, so
    /// an out-of-band edit that landed inside that window was marked as seen and never applied until
    /// somebody edited the file again.
    pub fn check_file_edit(&self, path: &Path, text: &str) -> Vec<String> {
        if path == self.path {
            return self.check_text(text);
        }
        // The file has to exist for this to be an edit of it -- and that answer is the caller's, not
        // the loader's, because the substitution below would happily supply text for a fragment
        // nobody has written yet.
        if let Err(e) = std::fs::read_to_string(path) {
            return vec![format!("{}: {e}", path.display())];
        }
        // The walk spells paths the way the `include:` that reached them spells them, and the caller
        // spells it the way its own file list does; comparing what both resolve to is the only
        // comparison that survives a symlinked configuration tree.
        let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        match Config::load_with(&self.path, &|file| {
            if std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf()) == target {
                Ok(text.to_string())
            } else {
                std::fs::read_to_string(file)
            }
        }) {
            Ok(cfg) => Self::check_candidate(&cfg),
            Err(errors) => errors,
        }
    }

    /// Take what is on disk as seen, without applying it. A file the parser dislikes is not worth
    /// another error every poll: it will be picked up again when it changes next.
    pub fn forgive_change(&self) {
        let next = self.watch_state().retaken();
        self.set_watch_state(next);
    }

    /// The `ETag` value of the configuration now live.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// Whether the last apply attempt succeeded.
    pub fn last_apply_ok(&self) -> bool {
        self.last_apply_ok.load(Ordering::Relaxed)
    }

    /// The live tables, one per listener, for the metrics scrape.
    pub fn tables(&self) -> &[Arc<ReloadableTable>] {
        &self.tables
    }

    pub fn runtime_snapshot(&self) -> RuntimeSnapshot {
        RuntimeSnapshot(self.runtime.load_full())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// How many *distinct* sites are live. A site served on two listeners is one site: [`Self::sites`]
    /// counts per listener (which is what the per-listener table wants), so anything that says
    /// "N 站点" has to use this, or a site on two ports is counted twice.
    #[cfg(test)]
    fn live_site_count(&self) -> usize {
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let generation = self.runtime.load_full();
        for table in &generation.tables {
            for site in table.sites() {
                names.insert(site.name.to_string());
            }
        }
        names.len()
    }

    /// Read all source files and the ETag under the same lock as writes. Out-of-band changes are
    /// detected by comparing bytes, not timestamps. A changing include listing cannot be mapped
    /// safely to the current source list and is reported as an error instead of returning a partial
    /// editable configuration.
    pub fn read_snapshot(&self) -> Result<ConfigSnapshot, String> {
        let _lock = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        let baseline = self.editable.lock().unwrap_or_else(|e| e.into_inner());
        let paths: Vec<_> = baseline.files.iter().map(|(p, _)| p.clone()).collect();
        let listing = expand_includes(&baseline.includes);
        if listing != baseline.listing {
            return Err("configuration include list changed on disk; reload before editing".into());
        }
        let files = read_edit_files(&paths);
        let mime = read_mime(baseline.mime.as_ref().map(|(path, _)| path.as_path()));
        let resource_paths: Vec<_> = baseline
            .resources
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        let resources = read_resources(&resource_paths);
        let ca_files = read_edit_files(&baseline.ca_paths);
        if files != read_edit_files(&paths)
            || mime != read_mime(baseline.mime.as_ref().map(|(path, _)| path.as_path()))
            || resources != read_resources(&resource_paths)
            || ca_files.iter().any(|(path, text)| {
                let expected = resources.iter().find(|(resource, _)| resource == path);
                match (text, expected) {
                    (Ok(text), Some((_, Ok(digest)))) => {
                        openssl::sha::sha256(text.as_bytes()) != *digest
                    }
                    _ => true,
                }
            })
            || listing != expand_includes(&baseline.includes)
        {
            return Err("configuration changed while reading; retry".into());
        }
        let pending = files != baseline.files
            || mime != baseline.mime
            || resources != baseline.resources
            || self.fallback().is_some();
        // Per-file half of the same comparison: a byte difference against the accepted generation.
        let pending_files: Vec<PathBuf> = files
            .iter()
            .filter(|(path, text)| {
                self.fallback().is_some()
                    || baseline
                        .files
                        .iter()
                        .find(|(base, _)| base == path)
                        .is_none_or(|(_, base)| match (base, text) {
                            (Ok(base), Ok(text)) => base != text,
                            // A file that read differently than the accepted generation did --
                            // including one that only reads as an error now.
                            _ => true,
                        })
            })
            .map(|(path, _)| path.clone())
            .collect();
        let files = files
            .into_iter()
            .map(|(p, text)| text.map(|text| (p, text)))
            .collect::<Result<Vec<_>, _>>()?;
        let mime = mime
            .map(|(path, text)| text.map(|text| (path, text)))
            .transpose()?;
        let ca_files = ca_files
            .into_iter()
            .map(|(path, text)| text.map(|text| (path, text)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ConfigSnapshot {
            version: self.version(),
            files,
            pending,
            pending_files,
            mime,
            ca_files,
            resources,
            includes: baseline.includes.clone(),
            listing,
        })
    }

    /// The entry file as it is on disk right now.
    pub fn file_text(&self) -> Result<String, String> {
        std::fs::read_to_string(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// The snapshot this process is running from instead of the entry file, if any.
    pub fn fallback(&self) -> Option<PathBuf> {
        self.fallback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Called by start-up when the entry file could not be loaded and the snapshot could.
    pub fn note_fallback(&self, dir: PathBuf) {
        *self
            .fallback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(dir);
    }

    /// Validate a configuration text without applying anything.
    pub fn check_text(&self, text: &str) -> Vec<String> {
        match self.parse_text(text) {
            Ok(cfg) => Self::check_candidate(&cfg),
            Err(errors) => errors,
        }
    }

    fn check_candidate(cfg: &Config) -> Vec<String> {
        let mut errors = Vec::new();
        if let Err(found) = SiteTable::build_all(cfg) {
            errors.extend(found);
        }
        if let Err(found) = crate::pool::validate_candidate(cfg) {
            errors.extend(found);
        }
        if let Err(found) = crate::tls::prepare_site_certs(cfg) {
            errors.extend(found);
        }
        // The same env rule `src/main.rs` applies before it binds anything
        // (`Config::ai_key_env_missing`): an `ai_proxy` site whose `api_key_env` is unset comes up
        // as a site that answers every request 502. A preflight that waves it through lets the
        // operator stop the running worker for a configuration that cannot serve anything.
        errors.extend(cfg.ai_key_env_missing());
        errors
    }

    /// Parse a configuration text as if it were the entry file.
    ///
    /// Includes are relative to the file they appear in, so the text has to be a file next to
    /// the real one for `conf.d/` to resolve; the temporary name is rewritten out of the errors
    /// so they keep naming the file the operator edits.
    fn parse_text(&self, text: &str) -> Result<Config, Vec<String>> {
        // One name per call: a reload from the watcher, a `SIGHUP` and a `POST /check` can all be
        // in flight, and two of them sharing a probe means one parses the other's text — or
        // deletes the file between the other's write and its read, which reports a good
        // configuration as broken.
        static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);
        let probe = self.path.with_extension(format!(
            "probe.{}.{}",
            std::process::id(),
            PROBE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let written = write_probe(&probe, text).map_err(|e| {
            // Not `<entry>.probe`: the real name carries this pid and a sequence number, and by the
            // time anybody reads the error the file is deleted either way. What failed is writing
            // *next to* the entry file, so name the file the operator has and say what is missing.
            vec![format!(
                "cannot write a validation probe next to {}: {e}",
                self.path.display()
            )]
        });
        let parsed = match written {
            Ok(()) => Config::load(&probe),
            Err(errors) => Err(errors),
        };
        let _ = std::fs::remove_file(&probe);
        let probe_name = probe.file_name().map(|n| n.to_string_lossy().into_owned());
        let parsed = parsed.map(|mut cfg| {
            // The parse read the probe, but this configuration came from the entry file. The
            // watcher polls `files`, so a probe path left in it would make the process's own
            // validation look like an out-of-band edit — and the Admin API would go looking for a
            // site in a file it deleted a moment ago.
            cfg.path = self.path.clone();
            cfg.files.retain(|file| file != &probe);
            cfg
        });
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

    /// Put new text into one of the configuration's own files and apply the result.
    ///
    /// `on` is the caller's `If-Match`, checked once this lock is held: the text goes into the file
    /// only while the version it was written against is still the one serving.
    ///
    /// Fragment text is substituted into the loader in memory. All route, pool and certificate
    /// preparation succeeds before the file is replaced or any runtime state is published.
    ///
    /// `note` is the caller's `X-Orbweb-Note`, for the audit row.
    #[cfg(test)]
    pub fn apply_file_edit(
        &self,
        on: IfMatch,
        path: &Path,
        text: &str,
        actor: &str,
        note: Option<&str>,
    ) -> Result<Applied, EditError> {
        // Serialize the candidate read, preparation, file replacement and publication.
        let _one_at_a_time = self
            .apply_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        self.apply_file_edit_locked(on, path, text, actor, note)
    }

    /// Apply a derived edit only if the complete snapshot used to construct it is still current.
    /// This also protects read-modify-write with `If-Match: *` from concurrent changes after its
    /// read while allowing it to start from a pending out-of-band edit.
    pub fn apply_snapshot_edit(
        &self,
        snapshot: &ConfigSnapshot,
        on: IfMatch,
        path: &Path,
        text: &str,
        actor: &str,
        note: Option<&str>,
    ) -> Result<Applied, EditError> {
        let _lock = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.version();
        let paths: Vec<_> = snapshot.files.iter().map(|(p, _)| p.clone()).collect();
        let files = read_edit_files(&paths);
        let same_files = files
            .iter()
            .zip(&snapshot.files)
            .all(|((a, text), (b, expected))| {
                a == b && text.as_ref().is_ok_and(|text| text == expected)
            });
        let current_mime = read_mime(snapshot.mime.as_ref().map(|(path, _)| path.as_path()));
        let same_mime = match (&snapshot.mime, current_mime) {
            (None, None) => true,
            (Some((path, expected)), Some((actual_path, Ok(actual)))) => {
                *path == actual_path && *expected == actual
            }
            _ => false,
        };
        let resource_paths: Vec<_> = snapshot
            .resources
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        if current != snapshot.version
            || !same_files
            || !same_mime
            || read_resources(&resource_paths) != snapshot.resources
            || expand_includes(&snapshot.includes) != snapshot.listing
        {
            return Err(EditError::Stale(Reject::Stale {
                current,
                pending_edit: current == snapshot.version,
            }));
        }
        if !paths.iter().any(|file| file == path) {
            return Err(EditError::Io(format!(
                "{}: not in configuration snapshot",
                path.display()
            )));
        }
        self.apply_file_edit_locked(on, path, text, actor, note)
    }

    fn apply_file_edit_locked(
        &self,
        on: IfMatch,
        path: &Path,
        text: &str,
        actor: &str,
        note: Option<&str>,
    ) -> Result<Applied, EditError> {
        // Before the file is touched, not when the request arrived: a fragment edit that queued
        // behind a `SIGHUP` would otherwise delete what that reload just brought in.
        if let Some(stale) = self.stale(on) {
            return Err(EditError::Stale(stale));
        }

        let previous = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) => return Err(EditError::Io(format!("{}: {e}", path.display()))),
        };
        if previous == text {
            return Err(EditError::NoChange(held_note(path, &self.path)));
        }
        let entry_text = if path == self.path {
            text.to_string()
        } else {
            self.file_text().map_err(EditError::Io)?
        };
        let parsed = if path == self.path {
            self.parse_text(text)
        } else {
            let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            Config::load_with(&self.path, &|file| {
                if std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf()) == target {
                    Ok(text.to_string())
                } else {
                    std::fs::read_to_string(file)
                }
            })
        };
        let cfg = parsed.map_err(|errors| EditError::Refused {
            reject: Reject::Invalid(errors),
            restored: true,
        })?;
        self.apply_candidate_locked(
            Source::ApiEdit,
            actor,
            false,
            note,
            Candidate {
                text: entry_text,
                config: cfg,
            },
            Some((path, text)),
        )
        .map_err(|reject| EditError::Refused {
            reject,
            restored: true,
        })
    }

    /// A rejection the file on disk caused: take what is there as seen, so the watcher does not
    /// report the same broken file on every poll. The running configuration is untouched either
    /// way, and the next edit to the file is noticed again like any other.
    fn rejected(&self, reject: Reject, source: &Source<'_>) -> Reject {
        // Only a reload read the candidate from disk. Refused API candidates have not been
        // written, so forgiving them could hide an unrelated pending disk edit.
        if matches!(source, Source::File) {
            self.forgive_change();
        }
        reject
    }

    /// Apply a change. Nothing is touched until the new configuration is known to be good.
    ///
    /// `note` is the `X-Orbweb-Note` of the request behind the change, kept for the audit row.
    /// Callers that bring an `If-Match` use [`Self::apply_on`].
    pub fn apply(
        &self,
        source: Source<'_>,
        actor: &str,
        note: Option<&str>,
    ) -> Result<Applied, Reject> {
        self.apply_on(IfMatch::Any, source, actor, note)
    }

    /// [`Self::apply`] with the `If-Match` the caller brought, checked again once the apply lock is
    /// held. Every Admin API write comes through here; `SIGHUP`, `POST /reload` and the watcher have
    /// no precondition and use [`Self::apply`].
    pub fn apply_on(
        &self,
        on: IfMatch,
        source: Source<'_>,
        actor: &str,
        note: Option<&str>,
    ) -> Result<Applied, Reject> {
        let outcome = self.apply_inner(on, source, actor, false, note);
        self.last_apply_ok.store(outcome.is_ok(), Ordering::Relaxed);
        outcome
    }

    /// Whether a write that expected `on` has lost its right to write. Called with the apply lock
    /// held, which is what makes it the answer rather than a hint: nothing can apply between this
    /// reading the version and the caller writing the file.
    fn stale(&self, on: IfMatch) -> Option<Reject> {
        let IfMatch::Version(expected) = on else {
            return None;
        };
        let current = self.version.load(Ordering::Acquire);
        if current != expected {
            return Some(Reject::Stale {
                current,
                pending_edit: false,
            });
        }
        // The version only moves when something is applied, so an editor's save that nobody has
        // applied yet hides behind a version that still matches; the file fingerprint is what sees it.
        let baseline = self.editable.lock().unwrap_or_else(|e| e.into_inner());
        let paths: Vec<_> = baseline.files.iter().map(|(p, _)| p.clone()).collect();
        if read_edit_files(&paths) != baseline.files
            || self.fallback().is_some()
            || read_mime(baseline.mime.as_ref().map(|(path, _)| path.as_path())) != baseline.mime
            || read_resources(
                &baseline
                    .resources
                    .iter()
                    .map(|(path, _)| path.clone())
                    .collect::<Vec<_>>(),
            ) != baseline.resources
            || expand_includes(&baseline.includes) != baseline.listing
        {
            return Some(Reject::Stale {
                current,
                pending_edit: true,
            });
        }
        None
    }

    /// Write the entry file and apply what can be applied; when the only thing standing in the way
    /// is structural, keep the file and say what needs `--upgrade` instead of refusing the write.
    ///
    /// `on` is the caller's `If-Match`, re-checked under the apply lock like everywhere else -- a
    /// staged write is a write, and the file it leaves behind is one a later `--upgrade` will run.
    ///
    /// The reason this exists is the ordinary one: a new `upstreams:` entry needs a new service
    /// (every backend pool has its own, with its own health probe), so no reload can bring it up --
    /// and a page that cannot write one cannot create a backend at all, because `409` means the
    /// file was never touched. Writing it is not a risk: nothing is pretended to be applied
    /// (`Applied::staged` names what is not), the running configuration keeps serving, and "the
    /// file leads the process, a restart settles it" is the state an out-of-band edit has always
    /// been able to create.
    ///
    /// The version moves -- the file's bytes did, and `GET /config`'s `ETag` is the file's
    /// generation, not the applied one -- while the structural fingerprint, the site tables, the
    /// pools and the `last-good` snapshot do not: this configuration has not been applied, so it
    /// must not become the thing a bad start falls back to.
    pub fn apply_or_stage(
        &self,
        on: IfMatch,
        text: &str,
        actor: &str,
        note: Option<&str>,
    ) -> Result<Applied, Reject> {
        let outcome = self.apply_inner(on, Source::Text(text), actor, true, note);
        self.last_apply_ok.store(outcome.is_ok(), Ordering::Relaxed);
        outcome
    }

    /// Apply a change the watcher thinks it saw, or nothing if it no longer exists.
    ///
    /// The poll that brought the watcher here ran without the apply lock, and an Admin API write can
    /// land in between. A write the configuration refused has by then written the old text back and
    /// taken the files as seen, so there is nothing left to apply -- and applying anyway spends a
    /// version, an audit line and a rollback slot on text identical to what is already serving,
    /// which is the phantom this watcher's own contract promises not to make.
    pub fn apply_watched(
        &self,
        actor: &str,
        note: Option<&str>,
    ) -> Result<Option<Applied>, Reject> {
        self.logs.reopen();

        let _one_at_a_time = self
            .apply_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if !self.config_changed() {
            return Ok(None);
        }
        let outcome = self.apply_locked(Source::File, actor, false, note);
        self.last_apply_ok.store(outcome.is_ok(), Ordering::Relaxed);
        outcome.map(Some)
    }

    fn apply_inner(
        &self,
        on: IfMatch,
        source: Source<'_>,
        actor: &str,
        stage: bool,
        note: Option<&str>,
    ) -> Result<Applied, Reject> {
        // Reopen the log files first, before anything can bail out: logrotate's `postrotate`
        // step only sends `orbweb reload`, and the moved-away file keeps the old fd until this
        // runs. A refused change or a broken configuration must not stop the rotation.
        self.logs.reopen();

        let _one_at_a_time = self
            .apply_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // The caller's `If-Match` was true when it asked; say no if it stopped being true while this
        // write waited for the lock. Not through `rejected()`: whatever moved the version is a real
        // change that has already been applied, and forgiving a change here would mark the *other*
        // party's edit as seen.
        if let Some(stale) = self.stale(on) {
            return Err(stale);
        }

        self.apply_locked(source, actor, stage, note)
    }

    /// The apply itself. The caller holds `apply_lock`. `stage` is [`Applier::apply_or_stage`]'s
    /// answer to a structural difference: write the file instead of refusing.
    fn apply_locked(
        &self,
        source: Source<'_>,
        actor: &str,
        stage: bool,
        note: Option<&str>,
    ) -> Result<Applied, Reject> {
        let text = match source {
            // Direct disk reloads read the entry here; derived API edits use the candidate path.
            Source::File | Source::ApiEdit => {
                self.file_text().map_err(|e| Reject::Invalid(vec![e]))?
            }
            Source::Text(text) => text.to_string(),
        };
        let cfg = match self.parse_text(&text) {
            Ok(cfg) => cfg,
            Err(errors) => return Err(self.rejected(Reject::Invalid(errors), &source)),
        };
        self.apply_candidate_locked(
            source,
            actor,
            stage,
            note,
            Candidate { text, config: cfg },
            None,
        )
    }

    fn apply_candidate_locked(
        &self,
        source: Source<'_>,
        actor: &str,
        stage: bool,
        note: Option<&str>,
        candidate: Candidate,
        edit: Option<(&Path, &str)>,
    ) -> Result<Applied, Reject> {
        let Candidate {
            mut text,
            config: cfg,
        } = candidate;
        let next_key = structural_parts(&cfg);
        let previous_key = self
            .key
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        if next_key != previous_key {
            let changed = changed_parts(&previous_key, &next_key);
            if !stage {
                return Err(self.rejected(Reject::Structural(changed), &source));
            }
            SiteTable::build_all(&cfg)
                .map_err(|errors| self.rejected(Reject::Invalid(errors), &source))?;
            crate::pool::validate_candidate(&cfg)
                .map_err(|errors| self.rejected(Reject::Invalid(errors), &source))?;
            crate::tls::prepare_site_certs(&cfg)
                .map_err(|errors| self.rejected(Reject::Invalid(errors), &source))?;
            let missing_keys = cfg.ai_key_env_missing();
            if !missing_keys.is_empty() {
                return Err(self.rejected(Reject::Invalid(missing_keys), &source));
            }
            return self.staged_write(&mut text, &cfg, &source, actor, changed, note);
        }
        let built = match SiteTable::build_all(&cfg) {
            Ok(built) => built,
            Err(errors) => return Err(self.rejected(Reject::Invalid(errors), &source)),
        };
        if built.len() != self.tables.len() {
            // `structural_parts` covers `listen:`, so this only fires on a fingerprint bug.
            return Err(self.rejected(
                Reject::Invalid(vec![format!(
                    "configuration has {} listener(s), the process serves {}",
                    built.len(),
                    self.tables.len()
                )]),
                &source,
            ));
        }

        // All fallible preparation precedes both disk writes and live pool/certificate mutation --
        // including the env rule `src/main.rs` applies before it binds anything: an `ai_proxy` site
        // whose `api_key_env` is unset serves nothing but 502s, and a reload that accepted one would
        // also rewrite the disk to ask for it.
        let missing_keys = cfg.ai_key_env_missing();
        if !missing_keys.is_empty() {
            return Err(self.rejected(Reject::Invalid(missing_keys), &source));
        }
        let prepared_pools = self
            .pools
            .prepare(&cfg)
            .map_err(|errors| self.rejected(Reject::Invalid(errors), &source))?;
        let prepared_certs = crate::tls::prepare_site_certs(&cfg)
            .map_err(|errors| self.rejected(Reject::Invalid(errors), &source))?;
        let epoch = crate::cache::prepare_generation(&cfg)
            .map_err(|error| self.rejected(Reject::Invalid(vec![error]), &source))?;
        if let Some(epoch) = epoch.as_deref() {
            for table in &built {
                table.set_cache_epoch(epoch).map_err(|error| {
                    self.rejected(Reject::Invalid(vec![error.to_string()]), &source)
                })?;
            }
        }

        // Once preparation succeeds, persist the candidate before publishing it. A crash in this
        // window restarts from the new disk configuration; failed preparation never changes it.
        if let Some((path, candidate)) = edit {
            write_atomic(path, candidate).map_err(|e| Reject::Invalid(vec![e]))?;
        } else if matches!(source, Source::Text(_)) {
            // A request body is not obliged to end in a newline; without one the file we write
            // would glue the next appended line onto the last one.
            if !text.ends_with('\n') {
                text.push('\n');
            }
            if let Err(e) = write_atomic(&self.path, &text) {
                return Err(Reject::Invalid(vec![e]));
            }
        }

        let sites_before = self.tables.iter().map(|table| table.site_count()).sum();
        let sites_after = built.iter().map(SiteTable::site_count).sum();
        // Static discovery and selector construction complete before the one publication point.
        // The certificate lock also serializes ACME writes, which merge with this generation.
        let next_pools = prepared_pools.generation();
        self.certs.publish_runtime(
            built.into_iter().map(Arc::new).collect(),
            next_pools,
            prepared_certs,
        );
        // Legacy discovery is only the shared health service's view; requests use the immutable
        // selectors above and do not wait for this background view to catch up.
        prepared_pools.publish();
        // Nudge the shared discovery view. The published request selectors are already complete;
        // their health-registry views stay live for as long as requests retain their generation.
        if tokio::runtime::Handle::try_current().is_ok() {
            let pools = self.pools.clone();
            tokio::spawn(async move { pools.refresh().await });
        }
        let version = self.version.fetch_add(1, Ordering::AcqRel) + 1;
        *self
            .key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next_key;
        // The snapshot of "this configuration applied" is the one thing a bad start afterwards can
        // fall back to, so it is taken here -- after the swap, not before. A snapshot that fails to
        // write does not undo an applied configuration; it only means the next bad start has less to
        // fall back on, and the operator hears about it in the log.
        let watched_now = config_paths(&cfg, &self.path);
        if let Err(why) = write_last_good_checked(&self.path, &watched_now, &cfg) {
            log::warn!("上一次能用的配置没写全({why})");
        }
        *self
            .fallback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        // The renewal plan follows the tables, so `auto_tls: true` on a new site starts issuing on
        // the next sweep instead of waiting for a restart.
        crate::acme::publish_plan(&cfg);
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
        // Same for the static byte cache: the window empties it on its own, so the number is only
        // interesting next to the budget it is allowed to use.
        if let Some(cache) = crate::filecache::handle() {
            log::info!(
                "file cache: {} of {} bytes held",
                cache.held(),
                cache.max_bytes()
            );
        }
        // What is on disk now is what is serving, so the watcher starts from here: an Admin API
        // write must not look like an out-of-band edit a moment later. Doing it after the swap
        // also picks up fragments a new `include:` brought in.
        self.set_watch_state(WatchState::taken(&cfg, &self.path));
        *self.editable.lock().unwrap_or_else(|e| e.into_inner()) =
            EditBaseline::taken(&cfg, &self.path);
        self.record(actor, version, &source, note);
        Ok(Applied {
            version,
            sites_before,
            sites_after,
            staged: Vec::new(),
        })
    }

    /// The write half of [`Applier::apply_or_stage`], with nothing applied: the file moves, the
    /// watcher's baseline moves with it (so this does not look like an out-of-band edit a moment
    /// later), one version and one audit line are spent, and the structural names come back for the
    /// response. The last-good snapshot is deliberately not refreshed -- a configuration that was
    /// never applied must not become the thing a bad start falls back to.
    fn staged_write(
        &self,
        text: &mut String,
        cfg: &Config,
        source: &Source<'_>,
        actor: &str,
        changed: Vec<String>,
        note: Option<&str>,
    ) -> Result<Applied, Reject> {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        if let Err(e) = write_atomic(&self.path, text) {
            return Err(Reject::Invalid(vec![e]));
        }
        self.set_watch_state(WatchState::taken(cfg, &self.path));
        *self.editable.lock().unwrap_or_else(|e| e.into_inner()) =
            EditBaseline::taken(cfg, &self.path);
        let version = self.version.fetch_add(1, Ordering::AcqRel) + 1;
        self.record(actor, version, source, note);
        let count = self.tables.iter().map(|t| t.site_count()).sum();
        log::info!(
            "配置写进 {}(版本 {version}),但 {} 要重启进程才生效",
            self.path.display(),
            changed.join("、")
        );
        Ok(Applied {
            version,
            sites_before: count,
            sites_after: count,
            staged: changed,
        })
    }

    /// Append one line to `server.admin.audit_log`, when it is configured.
    ///
    /// `note` is the caller's own words about the change (`X-Orbweb-Note`), and the audit row is the
    /// only durable place they exist: the note is never written into the configuration, so a diff of
    /// the entry file and the last-good snapshot cannot show why a version happened. It is a key that
    /// is either there or absent, never empty — a file whose every row ends `"note":""` teaches
    /// nothing, and "which changes have a reason with them" stops being a question you can ask.
    fn record(&self, actor: &str, version: u64, source: &Source<'_>, note: Option<&str>) {
        let Some(path) = &self.audit else { return };
        let mut line = serde_json::json!({
            "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "actor": actor,
            "version": version,
            "from_file": matches!(source, Source::File),
        });
        if let Some(text) = note {
            line["note"] = serde_json::Value::String(text.to_string());
        }
        let mut line = line.to_string();
        line.push('\n');
        if let Err(e) = append_line(path, &line) {
            log::warn!("cannot write {}: {e}", path.display());
        }
    }
}

/// The `NoChange` sentence for one of the configuration's own files: which file already says this,
/// and what kind of file it is. One place, because the note names the file, and a client that shows
/// it should not see two spellings of the same fact depending on which file the entry lives in.
fn held_note(path: &Path, entry: &Path) -> String {
    format!(
        "{} already holds this {}",
        path.display(),
        if path == entry {
            "configuration"
        } else {
            "fragment"
        }
    )
}

/// Write `text` to `path` through a temporary file in the same directory, so a reader either sees
/// the old file or the new one, and both the bytes and the new directory entry are on the disk
/// before this returns.
///
/// The file being replaced decides the mode and the ownership of the replacement, and a symlink is
/// followed rather than replaced: this writes the operator's configuration file, which may be
/// 0600 because it holds the admin token, and may be a link into a configuration manager's tree.
pub(crate) fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt, PermissionsExt as _};

    // A name per call: two writes in flight (an Admin API write while the watcher reloads) would
    // otherwise share one temporary file, and the loser's `rename` would move the winner's text
    // into place under the other's name.
    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
    // Write through a symlink to the file it points at. An entry file that is a link into a
    // Salt/Puppet/nix tree is written by that tree; renaming a new file over the link would detach
    // orbweb's copy from it, and from then on the manager's changes would stop taking effect with
    // nothing said anywhere.
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let tmp = target.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    // The mode and ownership of what is being replaced. A configuration that carries the admin
    // token is often 0600, and a file created by `fs::write` comes out at 0666 & ~umask -- 0644
    // under a normal umask, so the first API write would make a secret world-readable. Ownership
    // matters the other way round: a root-run process rewriting a file the config manager owns
    // must not leave it owned by root.
    let meta = std::fs::metadata(&target).ok();
    let mode = meta
        .as_ref()
        .map(|meta| meta.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
    {
        Ok(file) => file,
        Err(e) => return Err(format!("{}: {e}", tmp.display())),
    };
    if let Some(meta) = &meta {
        // Best effort: `chown` needs the right privileges, and a non-root process could not change
        // them anyway.
        let _ = std::os::unix::fs::chown(&tmp, Some(meta.uid()), Some(meta.gid()));
    }
    if let Err(e) = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", tmp.display()));
    }
    drop(file);
    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })?;
    // The directory entry has to reach the disk too. Without it the rename can be journalled
    // before the data is, and after a power cut the file comes back empty -- worse than the old
    // text surviving, because an empty entry file is one the process refuses to start on. Best
    // effort: not every filesystem allows a directory to be opened for this.
    if let Some(dir) = target.parent()
        && let Ok(handle) = std::fs::File::open(dir)
    {
        let _ = handle.sync_all();
    }
    Ok(())
}

/// Write the validation probe: the whole entry file, admin password included, for the length of one
/// parse. `fs::write` creates it at 0666 & ~umask -- 0644 under a normal umask -- which leaves the
/// secret readable by every local account while the parse runs, the same reason [`write_atomic`]
/// carries a mode over and the last-good snapshot is kept at 0600.
///
/// `O_EXCL` because the name is only unique per process: a pid reused after a crash that left its
/// probe behind must not find that file opened and re-chmod-ed, and a symlink planted at the name in
/// a world-writable configuration directory must not be written through. One stale name is removed
/// and the create retried once. Nothing is fsynced: the reader is this same process, and the file is
/// deleted when the parse is done.
fn write_probe(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt as _};

    let open = || {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    };
    let mut file = match open() {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(path)?;
            open()?
        }
        other => other?,
    };
    // `mode` above is masked by the umask, so it is set again explicitly: 0600 is the point of the
    // call, not a preference.
    if let Err(e) = file
        .set_permissions(std::fs::Permissions::from_mode(0o600))
        .and_then(|()| file.write_all(text.as_bytes()))
    {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(())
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

    /// Reload from the entry file, on the blocking pool.
    ///
    /// `apply_lock` is a `std::sync::Mutex` and an apply holds it across every blocking step in it;
    /// doing that on this service's own runtime thread parks the only thread this service has, with
    /// `shutdown.changed()` unable to be polled until the configuration is done being read, parsed,
    /// built and fsynced. The Admin API's applies have been on the pool since P1; this is the same
    /// rule with the other two callers.
    pub async fn reload_once(&self) -> Result<Applied, Reject> {
        let applier = self.applier.clone();
        // A reload nobody sent a request for has no note to carry: `actor: "sighup"` already says
        // who did it, and there is no "why" to ask a signal for.
        crate::admin::blocking(move || applier.apply(Source::File, "sighup", None)).await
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
                _ = hangup.recv() => match self.reload_once().await {
                    Ok(_) => {}
                    Err(e) => {
                        log::error!("reload failed, keeping the running configuration: {}", e.message())
                    }
                },
            }
        }
    }
}

/// Background service that reloads when the configuration files change on disk
/// (`server.watch_config: 5s`; off by default).
///
/// The poll is the mechanism that is *correct*: [`Applier::config_changed`] stats the very files
/// the running configuration was built from, and a stat cannot miss an edit, an overwrite, or a
/// fragment that appeared in a directory nobody had heard of. What a poll cannot do is be quick and
/// cheap at the same time -- `watch_config: 30s` makes an operator wait an average of fifteen
/// seconds for a save to land. So the directories those files live in are also watched
/// ([`crate::fswatch`]), and an event runs the same stat check immediately: the wait becomes
/// milliseconds, and a missed or never-arrived event costs one interval instead of a lost edit.
///
/// `orbweb reload` keeps working and keeps meaning the same thing -- the watcher only removes the
/// need to remember it. Changes the process made itself are not seen, because every applied change
/// records what the files look like afterwards.
///
/// [`Applier::config_changed`]: Applier::config_changed
pub struct ConfigWatcher {
    applier: Arc<Applier>,
    interval: Duration,
}

impl ConfigWatcher {
    pub fn new(applier: Arc<Applier>, interval: Duration) -> Self {
        ConfigWatcher { applier, interval }
    }
}

#[async_trait]
impl BackgroundService for ConfigWatcher {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        log::info!(
            "watching the configuration every {:?} for changes",
            self.interval
        );
        let mut events = crate::fswatch::FileEvents::default();
        let mut armed = Vec::new();
        enum Wake {
            Shutdown,
            Poll,
            Event,
        }
        loop {
            // 先挂监视,再等唤醒。目录来自「当前跑着的配置是从哪些文件读的」,而 `Applier::new` 就是拿
            // 那份配置建的,所以进程一起来就有清单 —— 不必等到第一次轮询。旧写法把挂监视放在唤醒之后,
            // 于是启动后的第一个周期里根本没有事件源:那期间的第一次编辑只能等轮询,`watch_config` 写
            // 多大就白等多久(20s 就是 20 秒)。它当时的解释是「启动的进程还没应用过任何东西,清单是
            // 空的」—— 那句与 `Applier::new`(它就用那份配置建 `WatchState`)对不上,清单从来不是空的。
            //
            // 每轮都比一次,因为目录集合会在三种情况下变:reload 之后配置读到了新目录;一个 fragment
            // 从没人盯的目录里冒出来(是它的 apply 把它放进 `watch_dirs()` 的);内核把监视丢了 ——
            // 队列溢出或目录被换掉时 `changed()` 会直接回来而不是继续睡。
            let dirs = self.applier.watch_dirs();
            if dirs != armed {
                armed = dirs;
                events = crate::fswatch::FileEvents::for_dirs(&armed);
                // 只在真的挂上时说这句话,而且数报的是内核接下的那几个,不是请求的那几个:没有事件源
                // 的平台上正确的说法是上面那行轮询周期;而配置里一个不存在的 include 目录会被内核拒掉,
                // 把它算进「在盯几个目录」就是报一个做不到的数。
                let watching = events.count();
                if watching > 0 {
                    log::info!(
                        "watching {watching} configuration director{} for changes",
                        if watching == 1 { "y" } else { "ies" }
                    );
                }
            }
            let wake = {
                let events = &events;
                tokio::select! {
                    _ = shutdown.changed() => Wake::Shutdown,
                    _ = tokio::time::sleep(self.interval) => Wake::Poll,
                    _ = events.changed() => Wake::Event,
                }
            };
            match wake {
                Wake::Shutdown => break,
                // 周期是兜底:它接住事件送不到的东西;在没有事件源的平台上,它就是全部机制。
                Wake::Poll | Wake::Event => self.check_and_apply().await,
            }
        }
    }
}

impl ConfigWatcher {
    /// Did the configuration on disk change since it was applied, and if so: apply it. Both the
    /// timer and the event source run this, which is the point -- an event is only ever a reason to
    /// look, never a substitute for looking.
    async fn check_and_apply(&self) {
        if !self.applier.config_changed() {
            return;
        }
        // Same reason as `ReloadService::reload_once`: the check is cheap, the apply it triggers is
        // not, and this runtime also owns the interval timer that decides when the next check
        // happens.
        let applier = self.applier.clone();
        // Same for the watcher: the edit came from the disk, so nobody was asked for a reason.
        match crate::admin::blocking(move || applier.apply_watched("watch", None)).await {
            // The change was ours after all: an API write that was refused put the old text back
            // while this check was on its way to the lock.
            Ok(None) => {}
            Ok(Some(applied)) => log::info!(
                "configuration changed on disk, applied version {}",
                applied.version
            ),
            Err(reject) => {
                // The refusal path already took the file as seen, so this error is printed once and
                // the next edit is noticed like any other.
                log::error!("watched configuration change refused: {}", reject.message());
            }
        }
    }
}

/// Send `SIGHUP` to the process named in `pid_file`.
pub fn signal_reload(pid_file: &Path) -> Result<(), String> {
    let pid = pid_of(pid_file)?;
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

/// The pid a running orbweb recorded in `pid_file`.
pub fn pid_of(pid_file: &Path) -> Result<i32, String> {
    let text =
        std::fs::read_to_string(pid_file).map_err(|e| format!("{}: {e}", pid_file.display()))?;
    text.trim()
        .parse()
        .map_err(|_| format!("{} does not hold a pid", pid_file.display()))
}

/// Send `SIGQUIT` to one process, which is pingora's graceful *upgrade*: it hands its listening
/// sockets to whoever is waiting on `upgrade_sock` and then exits. `SIGTERM` shuts a process down
/// *without* handing them over, which is why a hot restart cannot be done by stopping the old
/// process, and `SIGHUP` (a reload) is not it either.
///
/// This takes a pid rather than a pid file because the process that is starting up has usually
/// written its own pid into that file before it needs the old one.
pub fn signal_upgrade(pid: i32) -> Result<(), String> {
    // SAFETY: kill(2) accepts any pid/signal pair and only reports an error.
    let rc = unsafe { libc::kill(pid, libc::SIGQUIT) };
    if rc == 0 {
        log::info!("SIGQUIT sent to pid {pid}");
        Ok(())
    } else {
        Err(format!(
            "cannot signal pid {pid}: {}",
            std::io::Error::last_os_error()
        ))
    }
}

/// Is this pid a process that is still running?
pub fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 performs the permission/existence check without delivering anything.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// The process a `--upgrade` is supposed to take its listeners from: the pid in `pid_file`, when it
/// is alive and is an orbweb. A pid that has been recycled to some other program must not be
/// SIGQUIT'd on the way to restarting a proxy, and a process that is not there at all means there
/// is nothing to take over from -- waiting for descriptors nobody will send would just hang.
pub fn upgrade_source(pid_file: &Path) -> Option<i32> {
    let pid = pid_of(pid_file).ok()?;
    if pid <= 0 || pid as u32 == std::process::id() || !pid_alive(pid) {
        return None;
    }
    match same_program(pid) {
        Some(true) => Some(pid),
        Some(false) => {
            log::warn!(
                "{} names pid {pid}, which is not an orbweb: nothing to upgrade from",
                pid_file.display()
            );
            None
        }
        // No /proc (or no permission to read it): the liveness check is all there is.
        None => Some(pid),
    }
}

/// Whether `/proc/<pid>/exe` is a binary with our name, or `None` when that cannot be told. The
/// `(deleted)` suffix is what a replaced binary leaves behind, which is the usual reason for an
/// upgrade in the first place.
fn same_program(pid: i32) -> Option<bool> {
    let ours = std::path::Path::new(&std::env::current_exe().ok()?)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())?;
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let text = exe.to_string_lossy().into_owned();
    let text = text.strip_suffix(" (deleted)").unwrap_or(&text);
    Some(
        std::path::Path::new(text)
            .file_name()
            .is_some_and(|n| n.to_string_lossy() == ours),
    )
}

/// A `sockaddr_un` carries the path in `sun_path`, which is 108 bytes on Linux (104 on the BSDs)
/// including the trailing NUL. pingora's receiving end does `UnixAddr::new(path).unwrap()` then
/// `bind(...).unwrap()`, so a longer path is a panic -- inside `bootstrap()`, after the old process
/// has been told to drain.
const SUN_PATH_MAX: usize = if cfg!(target_os = "linux") { 107 } else { 103 };

/// Refuse a `--upgrade` whose receiving end cannot come up, *before* anyone is signalled. pingora
/// unlinks the socket path unconditionally (a regular file sitting there is deleted), and both
/// `bind()` and `fchmodat()` are `unwrap()`, so a missing/unwritable directory or an over-long path
/// does not fail the start-up cleanly -- it panics inside `bootstrap()` while the old process is
/// already draining. Checking first means the old process simply keeps serving.
pub fn check_upgrade_sock(path: &Path) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileTypeExt;

    let len = path.as_os_str().as_bytes().len();
    if len > SUN_PATH_MAX {
        return Err(format!(
            "server.upgrade_sock: {} is {len} bytes; a unix socket path must be {SUN_PATH_MAX} or fewer",
            path.display()
        ));
    }
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !dir.is_dir() {
        return Err(format!(
            "server.upgrade_sock: {} would be created in {}, which is not a directory",
            path.display(),
            dir.display()
        ));
    }
    let c_dir = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| format!("server.upgrade_sock: {} has an embedded NUL", dir.display()))?;
    // SAFETY: access(2) with W_OK only asks a question about the path.
    if unsafe { libc::access(c_dir.as_ptr(), libc::W_OK) } != 0 {
        return Err(format!(
            "server.upgrade_sock: {} is not writable by uid {}: {}",
            dir.display(),
            // SAFETY: geteuid(2) takes nothing and always succeeds.
            unsafe { libc::geteuid() },
            std::io::Error::last_os_error()
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && !meta.file_type().is_socket()
    {
        return Err(format!(
            "server.upgrade_sock: {} exists and is not a socket; the handover would unlink it",
            path.display()
        ));
    }
    Ok(())
}

/// Is the handover socket sitting somewhere any account on the host may create files?
///
/// The successor unlinks the path and binds it, so the window is on the sending side: between the
/// predecessor deciding to hand over and its `connect()`, whoever can create files in that directory
/// can own the name. The transfer now asks the kernel who is on the other end of the connection and
/// refuses a peer from another account, so taking the name no longer buys a stranger the listening
/// sockets -- it buys a *failed* upgrade, which is the other half of why the directory matters: a
/// handover that fails on a name collision is an outage the operator has to notice and retry.
///
/// `0o002` is the whole test; the sticky bit does not help here, since it protects existing files
/// from being removed by others, not new ones from being created.
pub fn upgrade_sock_exposure(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;

    let dir = path.parent().filter(|p| !p.as_os_str().is_empty())?;
    let mode = std::fs::metadata(dir).ok()?.mode();
    if mode & 0o002 == 0 {
        return None;
    }
    Some(format!(
        "server.upgrade_sock: {} sits in {}, which any account may write to (mode {:o}): another \
         account can take that name first, and the handover is then refused rather than hijacked, so \
         the upgrade fails and must be retried; put the socket in a directory only the service \
         account writes to",
        path.display(),
        dir.display(),
        mode & 0o7777
    ))
}

/// The lock that keeps two handovers apart: the socket path with `.lock` next to it.
pub fn upgrade_lock_path(sock: &Path) -> PathBuf {
    let mut name = sock.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

/// One handover at a time. pingora's receiving end unlinks the socket path before binding it, so two
/// `--upgrade` processes started together fight over that name: the second takes it, the first waits
/// for descriptors that went to the other one and then exits -- after having signalled the old
/// process. The caller holds the returned file until its own receiving end has run, which is exactly
/// the window the fight lives in.
pub fn upgrade_lock(sock: &Path) -> Result<std::fs::File, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let path = upgrade_lock_path(sock);
    // Nothing is ever written into this file -- it exists to be locked -- so `truncate` here is not
    // discarding anything, it just keeps the file empty, which is what `create` alone will not do.
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("server.upgrade_sock: cannot open {}: {e}", path.display()))?;
    // SAFETY: flock(2) on a fd we just opened; LOCK_NB so a contended lock answers us instead of
    // blocking a start-up.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Err(format!(
                "{} is held by another `--upgrade`: only one handover can run at a time",
                path.display()
            ));
        }
        return Err(format!("cannot lock {}: {e}", path.display()));
    }
    Ok(file)
}

/// The inode of the socket file sitting at `path`, if there is one.
pub fn sock_inode(path: &Path) -> Option<u64> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type().is_socket().then(|| meta.ino())
}

/// Has our own receiving end appeared on `sock`?
///
/// pingora unlinks the path and binds it inside `bootstrap()`, so "there is a socket here and it is
/// not the one that was here before" is the proof that the bind happened. Probing with `connect()`
/// is not an option: the receiving end accepts exactly one connection and reads the descriptors off
/// it, so a probe would eat the handover it was checking for.
pub fn upgrade_receiver_ready(sock: &Path, before: Option<u64>, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(ino) = sock_inode(sock)
            && Some(ino) != before
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What a `--upgrade` costs, phase by phase. pingora publishes the transitions
/// (`Server::watch_execution_phase`); this only stamps how far from "we decided to take over" each
/// one arrived, so a deploy can be read back from `/status` instead of transcribed from journald.
static HANDOVER: OnceLock<Mutex<Handover>> = OnceLock::new();

struct Handover {
    from_pid: i32,
    started: Instant,
    phases: Vec<(String, u64)>,
}

/// Start the clock. A no-op if it is already running (a process only upgrades once).
pub fn handover_begins(from_pid: i32) {
    let _ = HANDOVER.set(Mutex::new(Handover {
        from_pid,
        started: Instant::now(),
        phases: Vec::new(),
    }));
}

/// Stamp one handover phase, keeping the first time each name is seen. A no-op in a process that did
/// not start with `--upgrade`, which is why the admin service can call it on every bind.
pub fn handover_phase(name: &str) {
    let Some(slot) = HANDOVER.get() else { return };
    let mut trace = slot.lock().unwrap_or_else(|e| e.into_inner());
    let ms = trace.started.elapsed().as_millis() as u64;
    if !trace.phases.iter().any(|(seen, _)| seen == name) {
        trace.phases.push((name.to_string(), ms));
    }
}

/// `(from_pid, [(phase, ms since we decided to take over)])`, or `None` for a cold start.
pub fn handover_trace() -> Option<(i32, Vec<(String, u64)>)> {
    HANDOVER.get().map(|slot| {
        let trace = slot.lock().unwrap_or_else(|e| e.into_inner());
        (trace.from_pid, trace.phases.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::pool::Pools;

    #[test]
    fn a_pid_file_naming_nothing_running_is_nothing_to_upgrade_from() {
        let dir = std::env::temp_dir().join(format!("orbweb-upgrade-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("orbweb.pid");

        // Gone: reaped, so the pid is free again.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let dead = child.id();
        child.kill().expect("kill");
        child.wait().expect("wait");
        std::fs::write(&file, dead.to_string()).expect("write pid");
        assert!(!pid_alive(dead as i32), "the child should be gone by now");
        assert_eq!(
            upgrade_source(&file),
            None,
            "a dead pid is no upgrade source"
        );

        // Ours: taking over from yourself is a loop, not an upgrade.
        std::fs::write(&file, std::process::id().to_string()).expect("write pid");
        assert_eq!(
            upgrade_source(&file),
            None,
            "our own pid is no upgrade source"
        );

        // Not a pid at all.
        std::fs::write(&file, "not-a-pid\n").expect("write pid");
        assert_eq!(upgrade_source(&file), None);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn an_upgrade_socket_that_cannot_be_bound_is_refused_first() {
        // Why this check exists: pingora's receiving end does `UnixAddr::new(path).unwrap()`,
        // `bind(...).unwrap()` and `fchmodat(...).unwrap()`, and unlinks whatever is on the path
        // before any of that. Anything not caught here is a panic inside `bootstrap()` -- with the
        // old process already draining because the signal goes out on its own thread.
        let dir = std::env::temp_dir().join(format!("orbweb-upgrade-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");

        // A directory that is not there: bind() would fail with ENOENT.
        let missing = dir.join("nope/orbweb.sock");
        assert!(
            check_upgrade_sock(&missing).is_err(),
            "a missing directory is refused"
        );

        // A regular file on the path, which the handover would delete on its way past.
        let sock = dir.join("orbweb.sock");
        std::fs::write(&sock, "not a socket").expect("write");
        assert!(
            check_upgrade_sock(&sock).is_err(),
            "a regular file in the way is refused"
        );
        std::fs::remove_file(&sock).expect("remove");

        // A free path is fine, and so is the socket file a crashed process left behind -- that one
        // is what the handover is allowed to unlink.
        assert!(check_upgrade_sock(&sock).is_ok(), "a free path is accepted");
        std::os::unix::net::UnixListener::bind(&sock).expect("bind");
        assert!(
            check_upgrade_sock(&sock).is_ok(),
            "a leftover socket is not a reason to refuse"
        );

        // Longer than `sun_path` holds: `UnixAddr::new` would panic on it.
        let long = dir.join(format!("{}.sock", "l".repeat(120)));
        assert!(
            check_upgrade_sock(&long).is_err(),
            "a path that cannot fit in a sockaddr_un is refused"
        );
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn a_handover_socket_anyone_can_create_is_said_out_loud() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("orbweb-upgrade-exposure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let sock = dir.join("orbweb.sock");

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("private dir");
        assert_eq!(
            upgrade_sock_exposure(&sock),
            None,
            "a directory only the service account writes to is the shape we ask for"
        );

        // `/tmp`-shaped: any account may create the name here, so any account can be the one the
        // predecessor connects to. That is now refused rather than fatal, but it still costs an
        // upgrade, and this is the sentence that tells the operator to move the socket.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o1777))
            .expect("world-writable dir");
        let warning =
            upgrade_sock_exposure(&sock).expect("a world-writable directory is a warning");
        assert!(
            warning.contains("any account may write to") && warning.contains("1777"),
            "the warning has to name the directory and its mode: {warning}"
        );

        // A bare name has no directory of its own to judge.
        assert!(upgrade_sock_exposure(Path::new("orbweb.sock")).is_none());
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    /// The receiving end used to take one connection and then block reading descriptors off it, and
    /// it set the socket to `0666` while doing so -- so any local process that merely *connected*
    /// owned the handover, and the real predecessor got nothing. A silent peer now costs one bounded
    /// attempt and the descriptors still arrive.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_silent_peer_does_not_own_the_handover() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;

        let dir = std::env::temp_dir().join(format!("orbweb-silent-peer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("orbweb.sock").to_string_lossy().into_owned();

        let (_keep_peer, keep) = UnixStream::pair().expect("socketpair to hand over");
        let held = keep.as_raw_fd();
        let receive_path = path.clone();
        let receiver = std::thread::spawn(move || {
            let mut fds = pingora::server::Fds::new();
            let arrived = fds.get_from_sock(receive_path.as_str()).is_ok();
            (arrived, fds)
        });

        let started = std::time::Instant::now();
        while !std::path::Path::new(&path).exists() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "the receiving end never bound the socket"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777,
            0o600,
            "the transfer socket must not be reachable by other accounts"
        );

        // The peer that says nothing, then the predecessor that has the descriptors.
        let silent = UnixStream::connect(&path).expect("connect a silent peer");
        let mut out = pingora::server::Fds::new();
        out.add("127.0.0.1:80".to_string(), held);
        out.send_to_sock(path.as_str())
            .expect("the send is not refused by a probe in the way");

        let (arrived, fds) = receiver.join().expect("the receiving end finished");
        assert!(
            arrived,
            "a peer that connects and stays silent must not end the handover"
        );
        let received = *fds.get("127.0.0.1:80").expect("the descriptor arrived");
        // `Fds` does not close on drop, and the descriptor is ours to return.
        drop(unsafe { OwnedFd::from_raw_fd(received) });
        drop(silent);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn only_one_handover_runs_at_a_time() {
        // Two `--upgrade` processes started together fight over the socket path pingora unlinks and
        // rebinds; the loser exits after having signalled the old process.
        let dir = std::env::temp_dir().join(format!("orbweb-upgrade-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let sock = dir.join("orbweb.sock");
        let first = upgrade_lock(&sock).expect("first lock");
        assert!(
            upgrade_lock_path(&sock).exists(),
            "the lock lives next to the socket"
        );
        let err = upgrade_lock(&sock).expect_err("the second cannot get in");
        assert!(
            err.contains("another `--upgrade`"),
            "says who holds it: {err}"
        );
        drop(first);
        upgrade_lock(&sock).expect("the window closes and the lock is free again");
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn the_receiving_end_is_ready_when_the_path_holds_a_new_socket() {
        let dir = std::env::temp_dir().join(format!("orbweb-upgrade-ready-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let sock = dir.join("orbweb.sock");
        // Nothing on the path: not ready, and the wait has to be waited out rather than skipped.
        let started = std::time::Instant::now();
        assert!(
            !upgrade_receiver_ready(&sock, None, Duration::from_millis(120)),
            "no socket is not ready"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(100),
            "the wait is honoured"
        );
        // A socket appears, which is what pingora's bootstrap does.
        std::os::unix::net::UnixListener::bind(&sock).expect("bind");
        let inode = sock_inode(&sock).expect("a socket has an inode");
        assert!(
            upgrade_receiver_ready(&sock, None, Duration::from_secs(1)),
            "a socket where there was none is the signal"
        );
        // The inode we already knew about is not: signalling on a leftover is signalling at nothing.
        assert!(
            !upgrade_receiver_ready(&sock, Some(inode), Duration::from_millis(120)),
            "the same inode is not a new receiving end"
        );
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn a_live_pid_that_is_not_an_orbweb_is_not_signalled() {
        // The hazard is a recycled pid: SIGQUIT'ing whatever reused it would stop an unrelated
        // service on the way to restarting a proxy.
        let dir = std::env::temp_dir().join(format!("orbweb-upgrade-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("orbweb.pid");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        std::fs::write(&file, child.id().to_string()).expect("write pid");
        if cfg!(target_os = "linux") {
            assert_eq!(upgrade_source(&file), None, "`sleep` is not an orbweb");
        }
        child.kill().expect("kill");
        child.wait().expect("wait");
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    const BASE: &str = r#"
server:
  threads: 1
  daemon: false
listen:
  - id: web
    addr: 127.0.0.1:18099
sites:
  - name: one
    server_names: [one.test]
    listen: [web]
    locations:
      - path: /
        return:
          status: 200
          body: "one\n"
"#;

    /// Each variant differs in length as well as content: the watcher's key is size plus mtime,
    /// and two writes in the same instant must not look like no change at all.
    fn body(text: &str) -> String {
        BASE.replace("body: \"one\\n\"", &format!("body: \"{text}\\n\""))
    }

    struct Dir(std::path::PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("orbweb-reload-test-{name}"));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("temp dir");
            Dir(path)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn applier(path: &std::path::Path) -> Arc<Applier> {
        let cfg = Config::load(path).expect("the configuration loads");
        let built = SiteTable::build_all(&cfg).expect("the tables build");
        let tables = built
            .into_iter()
            .map(|table| {
                Arc::new(ReloadableTable::new(
                    "web".to_string(),
                    "127.0.0.1:8080".to_string(),
                    table,
                    false,
                    false,
                    1,
                ))
            })
            .collect();
        Applier::new(
            path.to_path_buf(),
            tables,
            Arc::new(Pools::empty()),
            Arc::new(crate::tls::CertStore::empty()),
            crate::logging::LogFiles::new(),
            &cfg,
            None,
        )
    }

    /// watcher 一上来就该有监视可挂:目录来自 `Applier::new` 手里那份配置,不是等到第一次轮询或第一次
    /// reload 才有。这条是那个不变量的守门断言 —— 少了它,watcher 只会在被叫醒一次之后才去挂监视,
    /// 启动后的第一个周期就没有事件源。
    #[test]
    fn a_fresh_applier_already_knows_which_directories_to_watch() {
        let dir = Dir::new("watch-dirs-at-startup");
        let inc = dir.0.join("conf.d");
        std::fs::create_dir(&inc).unwrap();
        std::fs::write(
            inc.join("10-site.yaml"),
            "sites:\n  - name: one\n    server_names: [one.test]\n    listen: [web]\n    locations:\n      - path: /\n        return:\n          status: 200\n          body: \"one\\n\"\n",
        )
        .unwrap();
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(
            &path,
            "server:\n  threads: 1\n  daemon: false\ninclude: [conf.d]\nlisten:\n  - id: web\n    addr: 127.0.0.1:18099\n",
        )
        .unwrap();
        let applier = applier(&path);
        let dirs = applier.watch_dirs();
        assert!(
            dirs.contains(&dir.0) && dirs.contains(&inc),
            "入口文件的目录与 include 目录都要在: {dirs:?}"
        );
        // 清单是照着盘上那份建的,所以它不算「有人改过」:watcher 挂上监视之后不该自己再来一次。
        assert!(!applier.config_changed(), "刚建好的 applier 不该报告改动");
    }

    /// 绑过 runtime 之后,监听口自己不再钉着启动那一代站点表:除了发布出去的那一代,不该再有
    /// 第二个持有者。以前 `swap` 永远握着它(每个监听口一份,进程寿命内不释放),那是「同一份
    /// 状态两个来源」—— 以后谁加一个 `swap` 读者,读到的就是过期那份。
    #[test]
    fn the_listener_does_not_pin_the_start_up_table() {
        let dir = Dir::new("no-gen-zero-pin");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).unwrap();
        let applier = applier(&path);
        assert!(!applier.tables.is_empty(), "夹具里至少该有一个监听口");
        let current = applier.tables[0].load();
        assert_eq!(
            Arc::strong_count(&current),
            2,
            "只该是「发布出去的那一代 + 手上这一个引用」,多出来的就是还在钉着旧表的持有者"
        );
    }

    #[test]
    fn editable_snapshot_and_conditional_write_do_not_lose_disk_edits() {
        let dir = Dir::new("snapshot-cas");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).unwrap();
        let applier = applier(&path);
        let first = applier.read_snapshot().unwrap();
        assert_eq!(first.files[0].1, BASE);
        assert_eq!(first.version, 1);
        assert!(!first.pending);
        std::fs::write(&path, body("out-of-band")).unwrap();
        applier.forgive_change();
        assert!(
            applier
                .apply_snapshot_edit(&first, IfMatch::Any, &path, &body("lost"), "test", None)
                .is_err()
        );
        let pending = applier.read_snapshot().unwrap();
        assert!(pending.pending);
        assert!(pending.files[0].1.contains("out-of-band"));
        assert!(
            applier
                .apply_snapshot_edit(
                    &pending,
                    IfMatch::Version(pending.version),
                    &path,
                    &body("lost"),
                    "test",
                    None
                )
                .is_err()
        );
        applier
            .apply_snapshot_edit(
                &pending,
                IfMatch::Any,
                &path,
                &body("explicit"),
                "test",
                None,
            )
            .unwrap();
        let after = applier.read_snapshot().unwrap();
        assert_eq!(after.version, first.version + 1);
        assert!(!after.pending);
        assert!(after.files[0].1.contains("explicit"));
    }

    #[test]
    fn snapshot_reads_are_paired_with_the_published_version() {
        let dir = Dir::new("snapshot-concurrent");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).unwrap();
        let applier = applier(&path);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let writer = {
            let applier = Arc::clone(&applier);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                applier
                    .apply(Source::Text(&body("new generation")), "test", None)
                    .unwrap();
            })
        };
        barrier.wait();
        let read = applier.read_snapshot().unwrap();
        match read.version {
            1 => assert_eq!(read.files[0].1, BASE),
            2 => assert!(read.files[0].1.contains("new generation")),
            other => panic!("unexpected version {other}"),
        }
        writer.join().unwrap();
        if read.version == 1 {
            assert!(
                applier
                    .apply_snapshot_edit(&read, IfMatch::Any, &path, &body("stale"), "test", None)
                    .is_err()
            );
        }
    }

    #[test]
    fn failed_snapshot_generation_preserves_the_previous_complete_generation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new("snapshot-generation");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_last_good(&path, std::slice::from_ref(&path)).unwrap();
        let snapshot = last_good_dir(&path);
        let old = std::fs::read_to_string(snapshot.join("current")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, body("secret")).unwrap();
        let missing = dir.0.join("missing.yaml");
        assert!(write_last_good(&path, &[path.clone(), missing]).is_err());
        assert_eq!(
            std::fs::read_to_string(snapshot.join("current")).unwrap(),
            old
        );
        assert!(load_last_good(&path).is_ok());
        write_last_good(&path, std::slice::from_ref(&path)).unwrap();
        let current = std::fs::read_to_string(snapshot.join("current")).unwrap();
        assert_ne!(old, current);
        assert_eq!(
            std::fs::metadata(&snapshot).unwrap().permissions().mode() & 0o077,
            0
        );
        assert_eq!(
            std::fs::metadata(snapshot.join(current).join("0"))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
        assert_eq!(
            std::fs::metadata(snapshot.join(old).join("0"))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }

    #[test]
    fn prior_generation_is_tightened_when_source_mode_is_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new("snapshot-tighten");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_last_good(&path, std::slice::from_ref(&path)).unwrap();
        let root = last_good_dir(&path);
        let old = std::fs::read_to_string(root.join("current")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        write_last_good(&path, std::slice::from_ref(&path)).unwrap();
        let current = std::fs::read_to_string(root.join("current")).unwrap();
        assert_eq!(
            std::fs::metadata(root.join(old).join("0"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o400
        );
        assert_eq!(
            std::fs::metadata(root.join(current).join("0"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o400
        );
    }

    /// A snapshot is two generations deep and no deeper: nothing reads anything older, every write
    /// walks and tightens whatever is in the directory, and a failed write used to leave its
    /// half-written generation behind forever.
    #[test]
    fn the_snapshot_keeps_two_generations_and_no_orphans() {
        let dir = Dir::new("snapshot-pruned");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).unwrap();
        let snapshot = last_good_dir(&path);
        let generations = || -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&snapshot)
                .expect("snapshot dir")
                .flatten()
                .filter_map(|item| {
                    let name = item.file_name().to_string_lossy().into_owned();
                    name.starts_with("generation-").then_some(name)
                })
                .collect();
            names.sort();
            names
        };

        for _ in 0..3 {
            write_last_good(&path, std::slice::from_ref(&path)).expect("snapshot");
        }
        // Somebody else's in-progress generation, older than everything written after this point.
        std::fs::create_dir(snapshot.join("generation-1-1")).expect("a foreign generation");
        for _ in 0..2 {
            write_last_good(&path, std::slice::from_ref(&path)).expect("snapshot");
        }

        let left = generations();
        assert!(
            left.contains(&std::fs::read_to_string(snapshot.join("current")).expect("pointer"))
                && left.contains(&"generation-1-1".to_string())
                && left.len() == 3,
            "the published generation and the one before it stay, a live writer's stays too: {left:?}"
        );
        assert!(load_last_good(&path).is_ok(), "the pointer still resolves");

        // A write that fails after creating its directory leaves no orphan for the next one to walk.
        let missing = dir.0.join("missing.yaml");
        assert!(write_last_good(&path, &[path.clone(), missing]).is_err());
        assert_eq!(
            generations(),
            left,
            "nothing was published, nothing was left"
        );
    }

    #[test]
    fn a_half_written_generation_never_evicts_the_complete_one() {
        let dir = Dir::new("snapshot-half-written");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).unwrap();
        let snapshot = last_good_dir(&path);
        let generations = || -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&snapshot)
                .expect("snapshot dir")
                .flatten()
                .filter_map(|item| {
                    let name = item.file_name().to_string_lossy().into_owned();
                    name.starts_with("generation-").then_some(name)
                })
                .collect();
            names.sort();
            names
        };

        write_last_good(&path, std::slice::from_ref(&path)).expect("first snapshot");
        write_last_good(&path, std::slice::from_ref(&path)).expect("second snapshot");
        let previous = std::fs::read_to_string(snapshot.join("current")).expect("pointer");

        // What a SIGKILL between `create_dir` and `manifest.json` leaves behind: a directory newer
        // than the last complete one, with no manifest and a pid that cannot be running.
        std::fs::create_dir(snapshot.join("generation-2147483646-1")).expect("half-written");

        write_last_good(&path, std::slice::from_ref(&path)).expect("third snapshot");

        let published = std::fs::read_to_string(snapshot.join("current")).expect("pointer");
        let mut wanted = vec![previous.clone(), published.clone()];
        wanted.sort();
        assert_eq!(
            generations(),
            wanted,
            "the half-written directory is cleared out instead of taking the reserved slot, so \
             the generation a reader of the old pointer still needs survives"
        );
        assert!(load_last_good(&path).is_ok(), "the pointer still resolves");
    }

    #[test]
    fn last_good_keeps_the_loaded_mime_table_and_rejects_mixed_generations() {
        let dir = Dir::new("snapshot-mime");
        let path = dir.0.join("orbweb.yaml");
        let mime = dir.0.join("mime.types");
        std::fs::write(&mime, "text/old sample;\n").unwrap();
        std::fs::write(
            &path,
            BASE.replace(
                "  daemon: false\n",
                "  daemon: false\n  mime_types: mime.types\n",
            ),
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        write_last_good_checked(&path, &config_paths(&cfg, &path), &cfg).unwrap();
        let snapshot = last_good_dir(&path);
        let old = std::fs::read_to_string(snapshot.join("current")).unwrap();
        std::fs::write(&mime, "text/new sample;\n").unwrap();
        assert!(write_last_good_checked(&path, &config_paths(&cfg, &path), &cfg).is_err());
        assert_eq!(
            std::fs::read_to_string(snapshot.join("current")).unwrap(),
            old
        );
        let restored = load_last_good(&path).unwrap();
        assert_eq!(
            restored.mime.content_type(Path::new("one.sample")),
            "text/old"
        );
        std::fs::remove_file(&mime).unwrap();
        let restored = load_last_good(&path).unwrap();
        assert_eq!(
            restored.mime.content_type(Path::new("one.sample")),
            "text/old"
        );
    }

    #[test]
    fn last_good_restores_the_snapshotted_upstream_ca() {
        let dir = Dir::new("snapshot-ca");
        let path = dir.0.join("orbweb.yaml");
        let ca = dir.0.join("ca.pem");
        let mut params = rcgen::CertificateParams::new(vec!["test-ca.example".into()]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let old_pem = params.self_signed(&key).unwrap().pem();
        std::fs::write(&ca, &old_pem).unwrap();
        std::fs::write(&path, format!("{BASE}\nupstreams:\n  app:\n    servers: ['127.0.0.1:19090']\n    tls: true\n    verify_cert: true\n    sni: app.test\n    ca_file: {}\n", ca.display())).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(
            cfg.upstreams["app"].ca_pem.as_deref(),
            Some(old_pem.as_str())
        );
        // A later replacement must not change the CA copied from the parsed configuration.
        std::fs::write(&ca, "a different CA").unwrap();
        let tables = SiteTable::build_all(&cfg)
            .unwrap()
            .into_iter()
            .map(|table| {
                Arc::new(ReloadableTable::new(
                    "web".into(),
                    "127.0.0.1:18099".into(),
                    table,
                    false,
                    false,
                    1,
                ))
            })
            .collect();
        let applier = Applier::new(
            path.clone(),
            tables,
            Arc::new(Pools::empty()),
            Arc::new(crate::tls::CertStore::empty()),
            crate::logging::LogFiles::new(),
            &cfg,
            None,
        );
        assert!(
            applier.config_changed(),
            "a CA changed during preparation must remain pending"
        );
        let editable = applier.read_snapshot().unwrap();
        assert!(editable.pending);
        assert_eq!(editable.ca_files[0].1, "a different CA");
        write_last_good_checked(&path, &config_paths(&cfg, &path), &cfg).unwrap();
        let restored = load_last_good(&path).unwrap();
        let saved = restored.upstreams["app"].ca_file.as_ref().unwrap();
        assert_ne!(saved, &ca);
        assert_eq!(std::fs::read_to_string(saved).unwrap(), old_pem);
        std::fs::remove_file(&ca).unwrap();
        write_last_good_checked(&path, &config_paths(&cfg, &path), &cfg)
            .expect("the CA was already captured before the source was removed");
        let restored = load_last_good(&path).expect("the original CA is no longer needed");
        let saved = restored.upstreams["app"].ca_file.as_ref().unwrap();
        let bundle = std::fs::read(saved).unwrap();
        assert_eq!(
            openssl::x509::X509::stack_from_pem(&bundle).unwrap().len(),
            1
        );
        std::fs::remove_file(saved).unwrap();
        assert!(
            load_last_good(&path).is_err(),
            "an incomplete generation must not be used"
        );
    }

    #[test]
    fn last_good_loads_certificates_after_original_files_are_deleted() {
        let dir = Dir::new("snapshot-certificate");
        let path = dir.0.join("orbweb.yaml");
        let cert_path = dir.0.join("cert.pem");
        let key_path = dir.0.join("key.pem");
        let mut params = rcgen::CertificateParams::new(vec!["one.test".into()]).unwrap();
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(30);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        std::fs::write(&cert_path, cert.pem()).unwrap();
        std::fs::write(&key_path, key.serialize_pem()).unwrap();
        let tls = format!(
            "    tls:\n      cert: {}\n      key: {}\n",
            cert_path.display(),
            key_path.display()
        );
        let text = BASE
            .replace(
                "    addr: 127.0.0.1:18099\n",
                &format!("    addr: 127.0.0.1:18099\n{tls}"),
            )
            .replace("    listen: [web]\n", &format!("    listen: [web]\n{tls}"));
        std::fs::write(&path, text).unwrap();
        let cfg = Config::load(&path).unwrap();
        write_last_good_checked(&path, &config_paths(&cfg, &path), &cfg).unwrap();
        std::fs::remove_file(&cert_path).unwrap();
        std::fs::remove_file(&key_path).unwrap();

        let restored = load_last_good(&path).expect("the snapshot contains both pairs");
        let listener_tls = restored.listen[0].tls.as_ref().unwrap();
        let site_tls = restored.sites[0].tls.as_ref().unwrap();
        assert_eq!(listener_tls.cert, site_tls.cert);
        assert_eq!(listener_tls.key, site_tls.key);
        assert_ne!(site_tls.cert, cert_path);
        let pair = crate::tls::CertPair::from_files(
            &site_tls.cert,
            &site_tls.key,
            crate::tls::Origin::Config,
        )
        .unwrap();
        assert!(pair.names.iter().any(|name| name == "one.test"));
    }

    #[test]
    fn mime_edits_invalidate_editable_snapshots() {
        let dir = Dir::new("editable-mime");
        let path = dir.0.join("orbweb.yaml");
        let mime = dir.0.join("mime.types");
        std::fs::write(&mime, "text/old sample;\n").unwrap();
        std::fs::write(
            &path,
            BASE.replace(
                "  daemon: false\n",
                "  daemon: false\n  mime_types: mime.types\n",
            ),
        )
        .unwrap();
        let applier = applier(&path);
        let snapshot = applier.read_snapshot().unwrap();
        assert_eq!(
            snapshot.mime.as_ref().and_then(|(_, text)| text.as_deref()),
            Some("text/old sample;\n")
        );
        std::fs::write(&mime, "text/new sample;\n").unwrap();
        assert!(applier.config_changed());
        assert!(
            applier
                .apply_snapshot_edit(&snapshot, IfMatch::Any, &path, &body("stale"), "test", None)
                .is_err()
        );
        assert!(applier.read_snapshot().unwrap().pending);
    }

    #[test]
    fn missing_external_include_never_mixes_live_and_snapshot_files() {
        let dir = Dir::new("snapshot-external");
        let external = dir.0.join("outside.yaml");
        std::fs::write(&external, "sites: []\n").unwrap();
        let config_dir = dir.0.join("config");
        std::fs::create_dir(&config_dir).unwrap();
        let path = config_dir.join("orbweb.yaml");
        std::fs::write(
            &path,
            format!("include: [{}]\n{}", external.display(), BASE),
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        write_last_good(&path, &config_paths(&cfg, &path)).unwrap();
        std::fs::remove_file(external).unwrap();
        assert!(load_last_good(&path).is_err());
    }

    /// A new `upstreams:` entry needs a service of its own, so no reload can bring it up -- and if
    /// the write is refused too, a page cannot create a backend at all. Staging writes the file,
    /// applies nothing, and names what waits for `--upgrade`.
    #[test]
    fn a_staged_write_keeps_the_file_and_names_what_waits_for_upgrade() {
        let dir = Dir::new("stage");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).expect("write");
        let applier = applier(&path);
        let before = applier.version();
        let with_backend =
            format!("{BASE}\nupstreams:\n  staged:\n    servers: [\"127.0.0.1:19999\"]\n");

        let applied = applier
            .apply_or_stage(IfMatch::Any, &with_backend, "tester", None)
            .expect("a change that only needs a restart is written, not refused");
        assert_eq!(
            applied.staged,
            vec!["upstream `staged` (added)".to_string()],
            "the response has to name what waits for --upgrade"
        );
        assert_eq!(
            applied.version,
            before + 1,
            "the file moved, so its ETag moves"
        );
        assert_eq!(applier.version(), applied.version);
        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(
            on_disk.contains("  staged:\n    servers: [\"127.0.0.1:19999\"]"),
            "the whole point is that the file says it now: {on_disk}"
        );

        // Nothing was pretended: the same text through the ordinary path is still refused, and the
        // running configuration still serves the one site it had.
        assert!(
            matches!(
                applier.apply(Source::File, "tester", None),
                Err(Reject::Structural(_))
            ),
            "a staged configuration must not become applicable by asking twice"
        );
        assert_eq!(applier.live_site_count(), 1);
        // The watcher's baseline moved with the file, so this does not look like an out-of-band edit
        // a moment later -- which is what would make every client's next write a 412.
        assert!(
            !applier.config_changed(),
            "a staged write has to leave no phantom un-applied edit"
        );
        // And it must not become the snapshot a bad start falls back to: it was never applied.
        assert!(
            !last_good_dir(&path).exists(),
            "a staged configuration cannot be the last good one"
        );
    }

    /// Staging is not "write without applying": when the text turns out to be applicable, the same
    /// call applies it, so the caller never has to know which kind of write it sent.
    #[test]
    fn a_staged_write_applies_what_it_can() {
        let dir = Dir::new("stage-applied");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).expect("write");
        let applier = applier(&path);
        let applied = applier
            .apply_or_stage(IfMatch::Any, &body("staged-but-live"), "tester", None)
            .expect("an applicable text is applied, staged or not");
        assert!(
            applied.staged.is_empty(),
            "nothing is waiting for a restart"
        );
        assert!(
            std::fs::read_to_string(&path)
                .expect("read")
                .contains("staged-but-live"),
            "the applied text is the file's text"
        );
        assert!(
            last_good_dir(&path).exists(),
            "an applied configuration is the fallback target"
        );
    }

    #[test]
    fn a_reorder_of_listen_is_refused_by_name_too() {
        // `apply` compares the whole fingerprint vector, which is order-sensitive on purpose (the
        // tables are zipped against `listen:`), but `changed_parts` matches entries by name and so
        // finds nothing when only the order moved. The refusal still has to point at something.
        let before = vec![
            ("listen `a`".to_string(), "x".to_string()),
            ("listen `b`".to_string(), "y".to_string()),
        ];
        let after = before.iter().rev().cloned().collect::<Vec<_>>();
        assert_eq!(
            changed_parts(&before, &after),
            vec!["listen: order".to_string()]
        );
        assert!(changed_parts(&before, &before).is_empty());
    }

    /// The admin address, password and audit path are read once when the service is built, so a write
    /// that changes them has to be refused by name rather than answered with a `200` that leaves the
    /// old password serving.
    #[test]
    fn rotating_the_admin_password_is_refused_by_name() {
        let dir = Dir::new("admintoken");
        let path = dir.0.join("orbweb.yaml");
        let with_admin = BASE.replace(
            "  daemon: false\n",
            "  daemon: false\n  admin:\n    listen: 127.0.0.1:18088\n",
        );
        std::fs::write(&path, &with_admin).expect("write");
        let applier = applier(&path);
        let rotated = with_admin.replace(
            "    listen: 127.0.0.1:18088\n",
            "    listen: 127.0.0.1:18088\n    password: rotated-by-hand\n",
        );
        match applier.apply(Source::Text(&rotated), "admin", None) {
            Err(Reject::Structural(changed)) => assert!(
                changed.iter().any(|part| part == "server.admin"),
                "{changed:?} should name server.admin"
            ),
            Err(other) => panic!("expected a structural refusal, got {other:?}"),
            Ok(applied) => {
                panic!("a password the running service cannot adopt applied anyway: {applied:?}")
            }
        }
    }

    /// The watcher must not chase the process's own writes: an Admin API change rewrites the entry
    /// file, and reloading that again would bump the version twice and audit a change nobody made.
    #[test]
    fn a_change_the_process_wrote_is_not_a_pending_change() {
        let dir = Dir::new("selfwrite");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).expect("write");
        let applier = applier(&path);
        assert!(
            !applier.config_changed(),
            "a fresh start has nothing pending"
        );

        applier
            .apply(Source::Text(&body("written by the api")), "admin", None)
            .expect("the change applies");
        assert!(
            !applier.config_changed(),
            "the file the process wrote itself must not look like an out-of-band edit"
        );

        std::fs::write(&path, body("edited elsewhere")).expect("write");
        assert!(
            applier.config_changed(),
            "an edit from outside is a pending change"
        );
    }

    /// A refused write must not mark a file the process never read as seen. The operator's edit is
    /// still sitting on disk; swallowing it would leave the file and the running configuration
    /// parted ways with nothing in the log to say so.
    #[test]
    fn a_refused_write_leaves_a_pending_edit_pending() {
        let dir = Dir::new("pending");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).expect("write");
        let applier = applier(&path);

        std::fs::write(&path, body("edited elsewhere")).expect("write");
        assert!(applier.config_changed(), "the edit is pending");

        assert!(
            applier
                .apply(
                    Source::Text("server: {threads: not a number}\n"),
                    "ui",
                    None
                )
                .is_err(),
            "a body the configuration refuses"
        );
        assert!(
            applier.config_changed(),
            "must not be taken as having seen a file the write never read"
        );
        assert!(
            applier.apply(Source::File, "watch", None).is_ok(),
            "and the edit is still there to be applied"
        );
    }

    /// `If-Match` is answered twice: when the request arrives, and again once the write holds the
    /// apply lock. Between those two a `SIGHUP`, a watcher poll or another request's apply can spend
    /// the version the caller read, and a write that then lands is the lost update the header exists
    /// to prevent.
    #[test]
    fn a_version_that_moved_while_the_write_queued_refuses_it() {
        let dir = Dir::new("stale");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).expect("write");
        let applier = applier(&path);
        let read = applier.version();

        // The caller read `read`; somebody else's change was applied while this write queued.
        let other = body("applied by someone else");
        applier
            .apply(Source::Text(&other), "admin", None)
            .expect("applied");
        let error = applier
            .apply_on(
                IfMatch::Version(read),
                Source::Text(&body("the write that queued")),
                "admin",
                None,
            )
            .expect_err("the version moved while this write queued");
        assert!(
            matches!(error, Reject::Stale { current, pending_edit: false } if current == read + 1),
            "{error:?}"
        );
        assert_eq!(
            applier.file_text().expect("entry file"),
            other,
            "the refused write never touched the file"
        );

        // `If-Match: *` and the version that really is current both still write.
        applier
            .apply_on(
                IfMatch::Any,
                Source::Text(&body("overwritten regardless")),
                "admin",
                None,
            )
            .expect("`If-Match: *` writes regardless");
        let now = applier.version();
        applier
            .apply_on(
                IfMatch::Version(now),
                Source::Text(&body("matched at last")),
                "admin",
                None,
            )
            .expect("the current version is writable");
    }

    /// The version only moves when something is applied, so an editor's save that nobody has applied
    /// (`watch_config` is off by default) hides behind a version that still matches. The file
    /// fingerprint is what refuses a write that would delete it.
    #[test]
    fn an_unapplied_edit_on_disk_refuses_a_write_that_expected_the_current_version() {
        let dir = Dir::new("staleedit");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).expect("write");
        let applier = applier(&path);
        let edited = body("edited in an editor, not applied");
        std::fs::write(&path, &edited).expect("out-of-band edit");

        let error = applier
            .apply_on(
                IfMatch::Version(applier.version()),
                Source::Text(&body("from the api")),
                "admin",
                None,
            )
            .expect_err("the disk holds an edit that was never applied");
        assert!(
            matches!(
                error,
                Reject::Stale {
                    pending_edit: true,
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(
            applier.file_text().expect("entry file"),
            edited,
            "the editor's text is still there to be applied"
        );
    }

    /// A fragment edit is refused before its file is touched rather than restored afterwards: the
    /// version it was written against had moved, so the text never went in at all.
    #[test]
    fn a_fragment_edit_that_queued_behind_another_change_writes_nothing() {
        let dir = Dir::new("stalefrag");
        let frag_dir = dir.0.join("conf.d");
        std::fs::create_dir_all(&frag_dir).expect("conf.d");
        let fragment = frag_dir.join("10-site.yaml");
        let held = |text: &str| {
            format!(
                r#"
sites:
  - name: two
    server_names: [two.test]
    listen: [web]
    locations:
      - path: /
        return:
          status: 200
          body: "{text}\n"
"#
            )
        };
        std::fs::write(&fragment, held("two")).expect("fragment");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(
            &path,
            "server:\n  threads: 1\n  daemon: false\ninclude: [conf.d]\nlisten:\n  - id: web\n    addr: 127.0.0.1:18099\n",
        )
        .expect("write");
        let applier = applier(&path);
        let read = applier.version();

        // Another change spends the version this edit was written against -- a reload of the very
        // same files will do, which is what a `SIGHUP` landing mid-request looks like.
        applier
            .apply(Source::File, "watch", None)
            .expect("the other change applied");
        let error = applier
            .apply_file_edit(
                IfMatch::Version(read),
                &fragment,
                &held("edited"),
                "admin",
                None,
            )
            .expect_err("the version moved while this edit queued");
        assert!(
            matches!(error, EditError::Stale(Reject::Stale { .. })),
            "{error:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&fragment).expect("fragment"),
            held("two"),
            "the refused edit never touched the fragment"
        );
    }

    /// Validation parses a copy of the entry file that sits next to it. The configuration still
    /// came from the entry file, and that is the list the watcher polls and the Admin API edits —
    /// a probe path in it would be a change nobody made, or a file the API goes looking in after
    /// the validator deleted it.
    #[test]
    fn the_probe_a_validation_wrote_is_not_one_of_the_configuration_files() {
        let dir = Dir::new("probe");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).expect("write");
        let applier = applier(&path);

        applier.check_text(&body("checked, not applied"));
        applier
            .apply(Source::Text(&body("applied")), "admin", None)
            .expect("applies");

        let files = applier.files();
        assert!(
            files.contains(&path),
            "the entry file is watched: {files:?}"
        );
        assert!(
            !files
                .iter()
                .any(|file| file.to_string_lossy().contains(".probe.")),
            "the probe the process deleted is not: {files:?}"
        );
        let left = std::fs::read_dir(&dir.0)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>();
        assert!(
            left.iter().all(|name| !name.contains(".probe.")),
            "and no probe is left behind: {left:?}"
        );
        assert!(
            !applier.config_changed(),
            "so validating a configuration is not a pending change"
        );
    }

    /// 写不下去 probe 时,报错要点名运维手上那个入口文件 —— 真实的 probe 名字带着 pid 和序号,而且
    /// 报错读到时早删了,让人去 `ls` 一个不存在的文件只是白费时间。
    #[test]
    fn a_probe_that_cannot_be_written_names_the_entry_file() {
        // SAFETY: geteuid(2) takes nothing and always succeeds.
        if unsafe { libc::geteuid() } == 0 {
            return; // root 不看目录权限,这里根本写不失败
        }
        use std::os::unix::fs::PermissionsExt as _;
        let dir = Dir::new("probefail");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).expect("write");
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o500))
            .expect("read-only dir");
        let errors = applier(&path).check_text(&body("cannot be validated"));
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o700))
            .expect("writable again");
        let text = errors.join("; ");
        assert!(
            text.contains("validation probe")
                && text.contains("orbweb.yaml")
                && !text.contains(".probe"),
            "the error has to name the file the operator has: {text}"
        );
    }

    /// The probe holds the whole entry file -- `server.admin.password` included -- while it is being
    /// parsed, so its mode is the contract: `fs::write` would have left it world-readable for the
    /// length of the parse, and a name left by an earlier process must not be reused as it is.
    #[test]
    fn the_validation_probe_is_readable_only_by_the_owner() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = Dir::new("probemode");
        let path = dir.0.join("orbweb.probe.1.1");
        std::fs::write(&path, "left behind by a crash, and 0644\n").expect("stale probe");
        super::write_probe(&path, "server:\n  admin:\n    password: hunter2\n").expect("probe");
        let mode = std::fs::metadata(&path)
            .expect("probe")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{}", path.display());
    }

    /// A file the parser dislikes is refused once and then left alone: the running configuration
    /// keeps serving, the error log does not grow every poll, and the next edit is still picked
    /// up.
    #[test]
    fn a_broken_file_is_refused_once_and_then_forgiven() {
        let dir = Dir::new("broken");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).expect("write");
        let applier = applier(&path);

        std::fs::write(&path, "server: {threads: not a number}\n").expect("write");
        assert!(applier.config_changed());
        assert!(
            applier.apply(Source::File, "watch", None).is_err(),
            "an unparsable file is refused"
        );
        assert!(!applier.config_changed(), "and not retried on every poll");

        std::fs::write(&path, body("fixed at last")).expect("write");
        assert!(applier.config_changed(), "the next edit is noticed again");
        assert!(
            applier.apply(Source::File, "watch", None).is_ok(),
            "and applies once the file is good"
        );
    }

    /// An included fragment is part of what the configuration came from, so editing it is a
    /// change even though the entry file did not move.
    #[test]
    fn an_edited_include_is_a_pending_change() {
        let dir = Dir::new("include");
        let frag_dir = dir.0.join("conf.d");
        std::fs::create_dir_all(&frag_dir).expect("conf.d");
        let fragment = frag_dir.join("10-site.yaml");
        std::fs::write(
            &fragment,
            r#"
sites:
  - name: two
    server_names: [two.test]
    listen: [web]
    locations:
      - path: /
        return:
          status: 200
          body: "two\n"
"#,
        )
        .expect("write");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(
            &path,
            "server:\n  threads: 1\n  daemon: false\ninclude: [conf.d]\nlisten:\n  - id: web\n    addr: 127.0.0.1:18099\n",
        )
        .expect("write");
        let applier = applier(&path);
        assert!(!applier.config_changed());

        std::fs::write(
            &fragment,
            r#"
sites:
  - name: two
    server_names: [two.test]
    listen: [web]
    locations:
      - path: /
        return:
          status: 200
          body: "two, edited\n"
"#,
        )
        .expect("write");
        assert!(
            applier.config_changed(),
            "the fragment is watched, not just the entry file"
        );
    }

    /// `GET /sites` marks a row not-live from the file that defines it, so the snapshot has to name
    /// *which* file is waiting instead of only saying that something is.
    #[test]
    fn a_pending_edit_names_the_file_that_carries_it() {
        let dir = Dir::new("pendingfile");
        let frag_dir = dir.0.join("conf.d");
        std::fs::create_dir_all(&frag_dir).expect("conf.d");
        let fragment = frag_dir.join("10-site.yaml");
        let site = |body: &str| {
            format!(
                "sites:\n  - name: two\n    server_names: [two.test]\n    listen: [web]\n    locations:\n      - path: /\n        return:\n          status: 200\n          body: \"{body}\\n\"\n"
            )
        };
        std::fs::write(&fragment, site("two")).expect("write");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(
            &path,
            "server:\n  threads: 1\n  daemon: false\ninclude: [conf.d]\nlisten:\n  - id: web\n    addr: 127.0.0.1:18099\n",
        )
        .expect("write");
        let applier = applier(&path);
        assert!(
            applier
                .read_snapshot()
                .expect("snapshot")
                .pending_files
                .is_empty(),
            "nothing waits against the generation that was just accepted"
        );

        std::fs::write(&fragment, site("two, edited")).expect("write");
        let snap = applier.read_snapshot().expect("snapshot after the edit");
        assert!(snap.pending, "the whole configuration is waiting too");
        assert_eq!(
            snap.pending_files,
            vec![fragment],
            "and the entry file is not among them: it still matches what was applied"
        );
    }

    /// A fragment nobody has read yet: no size and no mtime of a known file changes when it arrives,
    /// and the file list the watcher holds cannot contain a file it has never seen. The expansion of
    /// the `include:` entries is the only thing that can see it land.
    #[test]
    fn a_new_fragment_is_a_pending_change() {
        let dir = Dir::new("newfrag");
        let frag_dir = dir.0.join("conf.d");
        std::fs::create_dir_all(&frag_dir).expect("conf.d");
        std::fs::write(
            frag_dir.join("10-site.yaml"),
            r#"
sites:
  - name: one
    server_names: [one.test]
    listen: [web]
    locations:
      - path: /
        return:
          status: 200
          body: "one\n"
"#,
        )
        .expect("write");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(
            &path,
            "server:\n  threads: 1\n  daemon: false\ninclude: [conf.d]\nlisten:\n  - id: web\n    addr: 127.0.0.1:18099\n",
        )
        .expect("write");
        let applier = applier(&path);
        assert!(!applier.config_changed());

        std::fs::write(
            frag_dir.join("20-site.yaml"),
            r#"
sites:
  - name: two
    server_names: [two.test]
    listen: [web]
    locations:
      - path: /
        return:
          status: 200
          body: "two\n"
"#,
        )
        .expect("write");
        assert!(
            applier.config_changed(),
            "a fragment that just appeared is a pending change"
        );

        // An editor's backup in the same directory is not a fragment and must not look like one:
        // `PUT /config` answers 412 on this signal, and a false positive would block every write
        // until somebody thought to reload.
        applier.forgive_change();
        assert!(
            !applier.config_changed(),
            "and it is seen once, not forever"
        );
        std::fs::write(frag_dir.join("20-site.yaml~"), "half a file\n").expect("write");
        assert!(
            !applier.config_changed(),
            "a file no `include:` reads is not a change"
        );
    }

    /// Checking an edit of a fragment used to put the candidate in the file, read the whole
    /// configuration back and put the original back: two fsyncs under the apply lock, and a watcher
    /// baseline taken from a file the check itself had just touched -- so an operator's edit that
    /// landed inside that window was marked as seen and never applied until somebody edited the file
    /// again. The candidate is substituted in memory now, so there is nothing to leave behind and
    /// nothing to forgive.
    #[test]
    fn checking_a_fragment_edit_writes_nothing_and_forgives_nothing() {
        let dir = Dir::new("checkedit");
        let frag_dir = dir.0.join("conf.d");
        std::fs::create_dir_all(&frag_dir).expect("conf.d");
        let fragment = frag_dir.join("10-site.yaml");
        // A `return:` site rather than an `upstream:` one: a pool this `Applier` does not have yet
        // is refused by `Pools::apply` as a structural change, which would hide what is being
        // measured here. A dangling `listen:` is refused by the table build, same as a dangling
        // pool, and `m3_check.sh` covers the pool reference end to end.
        let on_disk = r#"
sites:
  - name: two
    server_names: [two.test]
    listen: [web]
    locations:
      - path: /
        return:
          status: 200
          body: "two\n"
"#;
        std::fs::write(&fragment, on_disk).expect("write");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(
            &path,
            "server:\n  threads: 1\n  daemon: false\ninclude: [conf.d]\nlisten:\n  - id: web\n    addr: 127.0.0.1:18099\n",
        )
        .expect("write");
        let applier = applier(&path);

        let bad = on_disk.replace("listen: [web]", "listen: [nosuch]");
        let errors = applier.check_file_edit(&fragment, &bad);
        assert!(
            errors.iter().any(|error| error.contains("nosuch")),
            "a listener that nobody defined is caught before the save, and named: {errors:?}"
        );
        assert!(
            applier
                .check_file_edit(&fragment, &on_disk.replace("two.test", "also.test"))
                .is_empty(),
            "a candidate that fits the rest of the configuration passes"
        );
        assert_eq!(
            applier
                .check_file_edit(&dir.0.join("nowhere.yaml"), on_disk)
                .first()
                .map(String::as_str)
                .unwrap_or_default(),
            format!(
                "{}: No such file or directory (os error 2)",
                dir.0.join("nowhere.yaml").display()
            )
            .as_str(),
            "a fragment that is not on disk is not an edit of anything"
        );

        assert_eq!(
            std::fs::read_to_string(&fragment).expect("read"),
            on_disk,
            "the fragment still holds exactly what it held"
        );
        let left = std::fs::read_dir(&frag_dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>();
        assert!(
            left.iter().all(|name| !name.contains(".tmp.")),
            "and a check leaves no temporary file behind: {left:?}"
        );

        // The hazard the disk swap had: an edit that shows up while a check is running used to be
        // re-baselined by the restore, so the watcher never applied it.
        std::fs::write(&fragment, on_disk.replace("two.test", "edited.test")).expect("write");
        assert!(applier.config_changed(), "the edit is pending");
        assert!(
            !applier.check_file_edit(&fragment, &bad).is_empty(),
            "a check runs over the middle of it"
        );
        assert!(
            applier.config_changed(),
            "and the check leaves it pending: taking a file the check never applied as seen is how \
             an operator's edit goes missing"
        );
        assert!(
            applier.apply(Source::File, "watch", None).is_ok(),
            "so the edit is still there to be applied"
        );
    }

    /// `Pools::apply` and `install_site_certs` run after the entry file has moved, so they are the two
    /// steps that can refuse a `PUT /config` whose text is already on the disk. Leaving it there means
    /// the next start loads a configuration this process refused to run -- it either fails outright or
    /// comes up from the last-good snapshot, and the operator was told neither of those when the write
    /// was refused. The write is put back, the same way a refused fragment edit is.
    #[test]
    fn a_refused_write_puts_the_entry_file_back() {
        let dir = Dir::new("undowrite");
        let path = dir.0.join("orbweb.yaml");
        std::fs::write(&path, BASE).expect("write");
        let applier = applier(&path);
        let before = applier.file_text().expect("entry file");

        // A certificate this process cannot read. Neither the parse nor the site tables open those
        // files, so the refusal arrives after the write -- which is the path under test.
        let candidate = BASE.replace(
            "    listen: [web]\n",
            "    listen: [web]\n    tls:\n      cert: missing.crt\n      key: missing.key\n",
        );
        assert_ne!(candidate, BASE, "the candidate has to be a change");
        let error = applier
            .apply(Source::Text(&candidate), "admin", None)
            .expect_err("an unreadable certificate is refused");
        assert!(
            error.message().contains("site `one`: tls"),
            "the refusal has to be the certificate, not the parse: {}",
            error.message()
        );
        assert_eq!(
            applier.file_text().expect("entry file"),
            before,
            "the refused text is not left in the entry file"
        );
        // Putting it back moves the file's mtime. Read as an edit, the watcher would apply the text
        // it just refused a second time -- as a version of its own, invalidating every `ETag`.
        assert!(
            !applier.config_changed(),
            "and the restore is not a pending change"
        );
    }

    /// `apply_locked` nudges the load balancers with `tokio::spawn(pools.refresh())`, guarded by
    /// `Handle::try_current().is_ok()` so that running an apply from a unit test -- outside any
    /// runtime -- is not a panic. Every apply now runs on the blocking pool (this file's two
    /// services and the Admin API alike), so the guard has to hold *there* too: if a blocking task
    /// had no runtime around it, a reload would quietly stop moving traffic to a changed `servers:`
    /// line until the next health-check refresh, and nothing would say so.
    #[tokio::test]
    async fn a_blocking_apply_still_has_a_runtime_to_spawn_on() {
        assert!(
            crate::admin::blocking(|| tokio::runtime::Handle::try_current().is_ok()).await,
            "a blocking apply must still be able to `tokio::spawn` the pool refresh"
        );
    }
}

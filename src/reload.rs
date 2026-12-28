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

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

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
            swap: ArcSwap::from_pointee(table),
            listen_id,
            addr,
            tls,
            h2,
            threads,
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
                s.grace_period,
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
        parts.push((
            format!("upstream `{name}`"),
            format!("{:?}", (&u.algorithm, &u.health_check)),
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
        WatchState {
            key: stat_key(&paths),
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
                "{} changed; apply with `orbweb run --upgrade` (a reload applies sites, backend \
                 membership and per-upstream options)",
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
pub struct Applier {
    path: PathBuf,
    tables: Vec<Arc<ReloadableTable>>,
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

/// Where one configuration file's copy lives inside the snapshot. Files outside the entry file's own
/// tree have no relative name to carry, so they are not snapshotted and are read from disk.
fn snapshot_name(entry: &Path, file: &Path) -> Option<PathBuf> {
    let rel = file.strip_prefix(entry.parent()?).ok()?.to_path_buf();
    (!rel.as_os_str().is_empty()).then_some(rel)
}

/// Copy one file into the snapshot with the source's own mode: a configuration can carry the admin
/// password, and a fresh copy made through `fs::write` comes out at `0666 & ~umask` -- world-readable
/// under a normal umask.
fn copy_snapshot(from: &Path, to: &Path) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt, PermissionsExt as _};

    let text = std::fs::read_to_string(from).map_err(|e| format!("{}: {e}", from.display()))?;
    let meta = std::fs::metadata(from).ok();
    let mode = meta
        .as_ref()
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o600);
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    // `create_new` first so the mode is on the `open`, then the atomic write copies it forward.
    if !to.exists() {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(to)
        {
            Ok(file) => {
                drop(file);
                if let Some(meta) = &meta {
                    let _ = std::os::unix::fs::chown(to, Some(meta.uid()), Some(meta.gid()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("{}: {e}", to.display())),
        }
    }
    write_atomic(to, &text)
}

/// Snapshot every file the configuration that just applied was built from. Called only after the
/// tables have swapped: a snapshot of something that failed to apply would become the thing the next
/// bad start falls back to.
pub fn write_last_good(entry: &Path, files: &[PathBuf]) -> Result<(), String> {
    let dir = last_good_dir(entry);
    let mut failure: Option<String> = None;
    for file in files {
        let Some(rel) = snapshot_name(entry, file) else {
            continue;
        };
        if let Err(e) = copy_snapshot(file, &dir.join(rel)) {
            // Keep going: half a snapshot is still better than none, and the load below reads
            // whatever is missing straight from disk.
            failure = Some(e);
        }
    }
    // The entry copy is the one that has to be there for a fallback to be possible at all.
    if !dir.join(entry.file_name().unwrap_or_default()).is_file() {
        return Err(format!("{}: 入口文件的缓存没写出来", dir.display()));
    }
    match failure {
        Some(why) => Err(why),
        None => Ok(()),
    }
}

/// Start from the snapshot: read the entry file's *cached* bytes (and each included file's cached
/// bytes where there is a copy), while every path in them still resolves against the real
/// configuration directory. That is why this goes through `load_with` with a read override rather
/// than by loading the snapshot as if it were the configuration -- loading it from its own directory
/// would point relative certificates and static roots inside the snapshot.
pub fn load_last_good(entry: &Path) -> Result<Config, Vec<String>> {
    let dir = last_good_dir(entry);
    let copy = dir.join(entry.file_name().unwrap_or_default());
    if !copy.is_file() {
        return Err(vec![format!("{}: 没有可用的上一次配置", dir.display())]);
    }
    let entry = entry.to_path_buf();
    Config::load_with(&entry, &|file| match snapshot_name(&entry, file) {
        Some(rel) if dir.join(&rel).is_file() => std::fs::read_to_string(dir.join(rel)),
        _ => std::fs::read_to_string(file),
    })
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
        Arc::new(Applier {
            path,
            tables,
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
        stat_key(&state.paths) != state.key || expand_includes(&state.includes) != state.listing
    }

    /// The directories the watch has to see into: the ones holding the files this configuration came
    /// from, and the directories an `include:` names. A fragment nobody has read yet has no entry in
    /// [`Self::files`] to name the directory it arrived in, which is why the second half is here.
    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        let state = self.watch_state();
        let mut dirs = crate::fswatch::directories(&state.paths);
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

    /// Which of those files changed, named individually. `GET /sites` answers with this per site:
    /// a block that is on disk but not in the live tables is a thing the operator has to see, not
    /// discover when a request still gets the old behaviour.
    pub fn stale_files(&self) -> Vec<PathBuf> {
        let state = self.watch_state();
        let now = stat_key(&state.paths);
        state
            .paths
            .iter()
            .filter(|path| {
                let applied = state.key.iter().find(|(at, _, _)| at == *path);
                let current = now.iter().find(|(at, _, _)| at == *path);
                match (applied, current) {
                    (Some(applied), Some(current)) => applied != current,
                    // Unstatable now (deleted between the two stats): treat it as changed.
                    _ => true,
                }
            })
            .cloned()
            .collect()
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
            Ok(cfg) => match SiteTable::build_all(&cfg) {
                Ok(_) => Vec::new(),
                Err(errors) => errors,
            },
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

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `(id, addr, sites, tls, h2)` for every socket this process is holding open.
    ///
    /// The page's 「新建站点」 needs the TLS flag to say which listener a site has to be added to for
    /// `https://` to work at all -- and it must not be guessed from the listener's name. The address
    /// is here because the file cannot answer it: the file says what *should* be listening, this
    /// says what is, and the gap between the two is an edit waiting for `--upgrade`.
    pub fn listeners(&self) -> Vec<(String, String, usize, bool, bool, usize)> {
        self.tables
            .iter()
            .map(|t| {
                (
                    t.listen_id().to_string(),
                    t.addr().to_string(),
                    t.site_count(),
                    t.tls(),
                    t.h2(),
                    t.threads(),
                )
            })
            .collect()
    }

    /// How many *distinct* sites are live. A site served on two listeners is one site: [`Self::sites`]
    /// counts per listener (which is what the per-listener table wants), so anything that says
    /// "N 站点" has to use this, or a site on two ports is counted twice.
    pub fn live_site_count(&self) -> usize {
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for table in self.tables.iter() {
            for site in table.load().sites() {
                names.insert(site.name.to_string());
            }
        }
        names.len()
    }

    /// The entry file as it is on disk right now.
    pub fn file_text(&self) -> Result<String, String> {
        std::fs::read_to_string(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// Whether the entry file already holds exactly this text, in which case the answer is the
    /// `NoChange` sentence for it. This is the entry-file twin of what [`Self::apply_file_edit`]
    /// answers for a fragment, and exists because one write path -- `admin::write_file` on an entry
    /// that lives in the entry file -- goes through `apply(Source::Text)` rather than a file edit:
    /// without this question a byte-identical rewrite there rewrites the file, re-applies the whole
    /// configuration and spends a version, an audit line and a rollback slot on nothing, and the
    /// `unchanged` answer means "the entry happens to live in a fragment".
    ///
    /// "Already" is judged against the file, not against what is serving, so a pending out-of-band
    /// edit stays pending. That is the rule `PUT /sites/{name}/enabled` already answers with
    /// (`edited == text`) and the rule the fragment path answers with; surfacing the pending edit is
    /// `GET /sites`'s `live: false` and `POST /reload` (or the watcher), not this branch's job.
    pub fn already_holds(&self, text: &str) -> Option<String> {
        // `apply_locked` appends a newline when the text lacks one, so a candidate that differs from
        // the file only by that last newline *is* the file.
        let normalized = if text.ends_with('\n') {
            text.to_string()
        } else {
            format!("{text}\n")
        };
        self.file_text()
            .ok()
            .filter(|current| *current == normalized)
            .map(|_| held_note(&self.path, &self.path))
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
    /// A fragment cannot be validated the way the entry file is: a probe copy of it would be
    /// picked up by the same `include:` glob as the real file, and the configuration would then
    /// contain that site twice. So the file moves first and comes back if `apply` refuses it.
    /// The window in between is the one any out-of-band edit already has — the watcher may apply
    /// the new text a moment early, which is the same content either way.
    ///
    /// `note` is the caller's `X-Orbweb-Note`, for the audit row.
    pub fn apply_file_edit(
        &self,
        on: IfMatch,
        path: &Path,
        text: &str,
        actor: &str,
        note: Option<&str>,
    ) -> Result<Applied, EditError> {
        // Write, apply, and -- when the apply refuses -- restore and re-baseline: one critical
        // section. The watcher polls without the lock, so a poll landing between the restore and the
        // re-baseline sees the restored file's fresh mtime, calls that a change, and applies text
        // identical to what is already serving -- a version and an audit line spent on nothing, and
        // every client's `ETag` invalidated for it.
        let _one_at_a_time = self
            .apply_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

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
        if let Err(e) = write_atomic(path, text) {
            return Err(EditError::Io(e));
        }
        match self.apply_locked(Source::ApiEdit, actor, false, note) {
            Ok(applied) => Ok(applied),
            Err(reject) => {
                // Back to what was there: the running configuration never moved, so the file
                // must not have either.
                let restored = write_atomic(path, &previous).is_ok();
                if restored {
                    // `rejected` re-baselined the watcher while the refused text was on disk; the
                    // file no longer holds it. Left alone, the next poll would see a change, apply
                    // the restored text as a brand-new version, bump the `ETag` every client holds,
                    // and fill the audit log with a change nobody made.
                    self.forgive_change();
                }
                Err(EditError::Refused { reject, restored })
            }
        }
    }

    /// A rejection the file on disk caused: take what is there as seen, so the watcher does not
    /// report the same broken file on every poll. The running configuration is untouched either
    /// way, and the next edit to the file is noticed again like any other.
    fn rejected(&self, reject: Reject, source: &Source<'_>) -> Reject {
        // Only a change that came off disk has been seen. A refused `Source::Text` never read the
        // file, and re-baselining there would mark an edit that is still pending as seen and drop
        // it without a word: the file and the running configuration would part ways for good. An
        // `ApiEdit` did put its text on disk, so it counts as seen even though the write is about
        // to be undone.
        if matches!(source, Source::File | Source::ApiEdit) {
            self.forgive_change();
        }
        reject
    }

    /// A refusal that arrived after the entry file had already been written: put the text it held
    /// before back, so the disk never ends up holding a configuration this process refused to run.
    /// Returns the rejection to hand back, with the file named in it when the text could not be put
    /// back -- the one mess the caller cannot see from the status code, and the reason the refusal is
    /// not simply swallowed on that path.
    fn undo_entry_write(
        &self,
        previous: Option<&str>,
        reject: Reject,
        source: &Source<'_>,
    ) -> Reject {
        if !matches!(source, Source::Text(_)) {
            // A fragment edit: the file that moved is the one [`Self::apply_file_edit`] writes back,
            // and it re-baselines the watcher itself.
            return self.rejected(reject, source);
        }
        let Reject::Invalid(errors) = reject else {
            return reject;
        };
        let mut errors = errors;
        match previous {
            Some(text) => match write_atomic(&self.path, text) {
                Ok(()) => {
                    // The refused text is off the disk again, but the file's mtime is fresh and the
                    // watcher reads that as somebody's edit: it would apply the restored text as a
                    // brand-new version, invalidate every `ETag` out there, and log a change nobody
                    // made. The running configuration never moved, so neither does the baseline.
                    self.forgive_change();
                }
                Err(why) => errors.push(format!(
                    "{} still holds the text that was refused: putting the previous text back failed \
                     ({why})",
                    self.path.display()
                )),
            },
            None => errors.push(format!(
                "{} now holds the text that was refused: the text it held before could not be read \
                 back to be put there",
                self.path.display()
            )),
        }
        Reject::Invalid(errors)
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
        if self.config_changed() {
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
        let mut text = match source {
            // An `ApiEdit` already put its text in the file, so from here it is a file read like
            // any other; what it is stored in the audit log as differs, not what gets applied.
            Source::File | Source::ApiEdit => {
                self.file_text().map_err(|e| Reject::Invalid(vec![e]))?
            }
            Source::Text(text) => text.to_string(),
        };
        let cfg = match self.parse_text(&text) {
            Ok(cfg) => cfg,
            Err(errors) => return Err(self.rejected(Reject::Invalid(errors), &source)),
        };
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

        // The file goes first: what is on disk must not lag behind what is serving, or the next
        // start-up would silently roll the change back. And it keeps what was there, because the two
        // steps after the write can still refuse: an entry file left holding a configuration this
        // process refused to run is a restart that either fails outright or comes up from the
        // last-good snapshot, and neither is what the caller was told when the write was refused.
        let mut previous: Option<String> = None;
        if matches!(source, Source::Text(_)) {
            // A request body is not obliged to end in a newline; without one the file we write
            // would glue the next appended line onto the last one.
            if !text.ends_with('\n') {
                text.push('\n');
            }
            previous = std::fs::read_to_string(&self.path).ok();
            if let Err(e) = write_atomic(&self.path, &text) {
                return Err(Reject::Invalid(vec![e]));
            }
        }

        // Backends and per-upstream options move in place, and `Pools::apply` refuses before it
        // touches anything, so a configuration it dislikes still leaves this one intact. It runs
        // after the write, and the write is put back when it refuses: the pools and the entry file
        // move together or not at all, which is the same rule a refused fragment edit already
        // follows. A file that leads the running configuration is what an out-of-band edit and a
        // staged write (`X-Orbweb-Stage`) create on purpose; a refused write is not that.
        if let Err(errors) = self.pools.apply(&cfg) {
            return Err(self.undo_entry_write(
                previous.as_deref(),
                Reject::Invalid(errors),
                &source,
            ));
        }
        // `sites[].tls` moves with the same rule as the pools: it can refuse, one unreadable
        // certificate leaves the store holding exactly what it held, and the file goes back to
        // whatever the store is actually serving.
        if let Err(errors) = crate::tls::install_site_certs(&cfg, &self.certs) {
            return Err(self.undo_entry_write(
                previous.as_deref(),
                Reject::Invalid(errors),
                &source,
            ));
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
        // The snapshot of "this configuration applied" is the one thing a bad start afterwards can
        // fall back to, so it is taken here -- after the swap, not before. A snapshot that fails to
        // write does not undo an applied configuration; it only means the next bad start has less to
        // fall back on, and the operator hears about it in the log.
        let watched_now = config_paths(&cfg, &self.path);
        if let Err(why) = write_last_good(&self.path, &watched_now) {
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
        let version = self.version.fetch_add(1, Ordering::AcqRel) + 1;
        self.record(actor, version, source, note);
        let count = self.tables.iter().map(|t| t.site_count()).sum();
        log::info!(
            "配置写进 {}(版本 {version}),但 {} 要 `orbweb run --upgrade` 才生效",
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
                // The interval is the fallback: it catches what an event could not deliver, and on
                // a platform with no event source it is the whole mechanism.
                Wake::Poll | Wake::Event => {
                    self.check_and_apply().await;
                    // Re-arm whenever the directories behind the configuration are not the ones the
                    // watch covers. Three ways that happens, and the first is the common one: a
                    // process that starts has not applied anything yet, so the list is empty and the
                    // watch can only go up after the first poll has taken the state. The others are a
                    // fragment that arrived from a directory nobody was watching (its apply put it in
                    // `watch_dirs()`), and a watch the kernel dropped -- an overflowed queue or a
                    // replaced directory returns from `changed()` instead of sleeping.
                    let dirs = self.applier.watch_dirs();
                    if dirs != armed {
                        armed = dirs;
                        events = crate::fswatch::FileEvents::for_dirs(&armed);
                        // Only when it actually went up: on a platform with no event source the
                        // right message is the poll interval printed above, not a claim.
                        if events.watching() {
                            log::info!(
                                "watching {} configuration director{} for changes",
                                armed.len(),
                                if armed.len() == 1 { "y" } else { "ies" }
                            );
                        }
                    }
                }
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

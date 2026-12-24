//! orbweb — a pingora-based, nginx-like reverse proxy.
//!
//! `orbweb check` validates a configuration, `orbweb run` serves it.

mod access;
mod acme;
mod admin;
mod cache;
mod config;
mod edit;
mod limits;
mod live;
mod logger;
mod logging;
mod metrics;
mod pool;
mod proxy;
mod reload;
mod router;
mod staticfile;
mod tls;
mod ui;

/// A proxy allocates per request, and how much that costs decides the throughput it can offer:
/// pingora's case-preserving header map takes a `Bytes` and a `HeaderName` for every header name it
/// is given, so one proxied request writes a dozen small blocks and frees them again. The system
/// allocator serialises that on locks shared with the other worker threads, which is where the gap
/// to nginx (whose per-request pool almost never calls `malloc`) opens up. mimalloc keeps a free
/// list per thread and takes no lock for blocks this size — see `tune_allocator` for what that
/// costs in resident memory, which is the other half of the trade.
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// mimalloc's own defaults assume a process that would rather keep memory than give it back.
///
/// Both settings below were measured on the proxy fixture (`tmp/proxy_profile.sh`): at their
/// defaults mimalloc holds 11 MiB more resident memory at startup and 10 MiB more after a load than
/// the same binary with the system allocator, which is the difference between "about as small as
/// nginx" and "twice nginx" in the benchmark table. Neither costs measurable throughput.
fn tune_allocator() {
    // Option positions in mimalloc's own `mi_option_t`. The sys crate's constants carry names from
    // an older enum and stop before `mi_option_purge_delay`, so both options are spelled out by
    // position here. The assert pins that numbering to an option the crate does name by value, so a
    // mimalloc bump that shuffles the enum fails in a debug build instead of quietly setting the
    // wrong option.
    const ALLOW_LARGE_OS_PAGES: libmimalloc_sys::mi_option_t = 6;
    const PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;
    assert_eq!(
        libmimalloc_sys::mi_option_use_numa_nodes,
        16,
        "mimalloc changed its option numbering; re-derive ALLOW_LARGE_OS_PAGES and PURGE_DELAY"
    );
    unsafe {
        // 2 MiB pages: one touched byte makes 2 MiB resident, and a proxy's working set is a few
        // hundred small blocks per thread, not large contiguous buffers.
        libmimalloc_sys::mi_option_set(ALLOW_LARGE_OS_PAGES, 0);
        // Hand a page back as soon as its last block is freed instead of 10 ms later: a burst
        // leaves pages empty that would otherwise stay counted in RSS for the rest of the run.
        libmimalloc_sys::mi_option_set(PURGE_DELAY, 0);
    }
}

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use clap::{Parser, Subcommand};
use openssl::ssl::SslFiletype;
use pingora::listeners::tls::TlsSettings;
use pingora::prelude::{Opt, Server, background_service};
use pingora::proxy::http_proxy_service;
use pingora::server::ShutdownWatch;
use pingora::server::configuration::ServerConf;
use pingora::services::background::BackgroundService;

use crate::admin::AdminService;
use crate::config::{Config, DEFAULT_PID_FILE, DEFAULT_UPGRADE_SOCK, TlsConfig, parse_byte_size};
use crate::limits::Limiters;
use crate::pool::build_pools;
use crate::proxy::Orbweb;
use crate::reload::{
    Applier, ConfigWatcher, ReloadService, ReloadableTable, signal_reload, upgrade_source,
};
use crate::router::SiteTable;
use crate::tls::{CertPair, CertStore, SniSelector};

const DEFAULT_CONFIG: &str = "conf/orbweb.yaml";

#[derive(Parser)]
#[command(
    name = "orbweb",
    version,
    about = "A pingora-based, nginx-like high performance reverse proxy."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the configuration.
    Run {
        /// Path to the entry configuration file.
        #[arg(short, long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
        /// Detach into the background.
        #[arg(long)]
        daemon: bool,
        /// Take listening sockets over from a running instance.
        #[arg(long)]
        upgrade: bool,
        /// Parse TLS material, bind every listener, then exit without serving.
        #[arg(long)]
        test: bool,
    },
    /// Validate the configuration and print a summary.
    Check {
        /// Path to the entry configuration file.
        #[arg(short, long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Ask a running instance to re-read its configuration (SIGHUP).
    Reload {
        /// Path to the entry configuration file, read for its `pid_file`.
        #[arg(short, long, default_value = DEFAULT_CONFIG)]
        config: PathBuf,
    },
}

fn main() -> ExitCode {
    tune_allocator();
    // Our own logger, because the threshold has to be movable while the process runs
    // (`PUT /log/level`) and a logger that filtered with its own start-up copy of `RUST_LOG` would
    // quietly ignore the new one.
    if let Err(e) = logger::init() {
        eprintln!("orbweb: {e}");
        return ExitCode::FAILURE;
    }
    let cli = Cli::parse();
    match cli.command {
        Command::Check { config } => cmd_check(&config),
        Command::Reload { config } => cmd_reload(&config),
        Command::Run {
            config,
            daemon,
            upgrade,
            test,
        } => cmd_run(&config, daemon, upgrade, test),
    }
}

fn cmd_check(path: &Path) -> ExitCode {
    let cfg = match Config::load(path) {
        Ok(cfg) => cfg,
        Err(errors) => return fail(errors),
    };
    for l in &cfg.listen {
        println!(
            "listen {}  {}  {}",
            l.id,
            l.addr,
            if l.tls.is_some() { "tls" } else { "plain" }
        );
    }
    for (name, u) in &cfg.upstreams {
        println!(
            "upstream {name}  {} server(s)  {:?}{}",
            u.servers.len(),
            u.algorithm,
            match &u.health_check {
                Some(hc) if hc.enabled => format!("  health check {:?}", hc.kind),
                _ => "  passive only".to_string(),
            }
        );
    }
    for l in &cfg.listen {
        match SiteTable::build(&cfg, &l.id) {
            Ok(table) => println!("listener {} routes {} site(s)", l.id, table.site_count()),
            Err(errors) => return fail(errors),
        }
    }
    // Certificates are parsed here so that `check` catches a broken key, not just a missing
    // one; ports are left alone because a running instance already holds them.
    if let Err(errors) = preflight(&cfg, false) {
        return fail(errors);
    }
    println!(
        "{} site(s), {} upstream(s), {} listener(s): configuration is valid",
        cfg.sites.len(),
        cfg.upstreams.len(),
        cfg.listen.len()
    );
    ExitCode::SUCCESS
}

/// `orbweb reload`: the running process owns the SIGHUP handling, this only finds its pid.
fn cmd_reload(path: &Path) -> ExitCode {
    let cfg = match Config::load(path) {
        Ok(cfg) => cfg,
        Err(errors) => return fail(errors),
    };
    let pid_file = cfg
        .server
        .pid_file
        .clone()
        .unwrap_or_else(|| DEFAULT_PID_FILE.to_string());
    match signal_reload(Path::new(&pid_file)) {
        Ok(()) => {
            println!("orbweb: reload requested from the process in {pid_file}");
            ExitCode::SUCCESS
        }
        Err(e) => fail(vec![e]),
    }
}

fn cmd_run(path: &Path, daemon: bool, upgrade: bool, test: bool) -> ExitCode {
    let cfg = match Config::load(path) {
        Ok(cfg) => Arc::new(cfg),
        Err(errors) => return fail(errors),
    };

    // The new process fetches the listening sockets from the old one over the upgrade socket,
    // which pingora only implements on Linux. Without this the attempt dies inside bootstrap
    // with a bare `ECONNREFUSED` and nothing says why.
    if upgrade && !cfg!(target_os = "linux") {
        return fail(vec![
            "--upgrade hands listening sockets to the new process, which pingora supports on Linux only"
                .to_string(),
        ]);
    }

    let daemon = cfg.server.daemon || daemon;
    if cfg.server.error_log.is_some() && !daemon {
        log::warn!(
            "server.error_log only takes effect with daemon: true; logs go to stderr in the foreground"
        );
    }
    // pingora only changes account inside `daemonize()`, which it calls when `daemon` is on;
    // a foreground unit drops privileges with `User=`/`Group=` in the unit file instead.
    if (cfg.server.user.is_some() || cfg.server.group.is_some()) && !daemon {
        log::warn!(
            "server.user/server.group only take effect with daemon: true; run under systemd with User=/Group=, or start orbweb as that account"
        );
    }
    let pid_file = cfg
        .server
        .pid_file
        .clone()
        .unwrap_or_else(|| DEFAULT_PID_FILE.to_string());
    let upgrade_sock = cfg
        .server
        .upgrade_sock
        .clone()
        .unwrap_or_else(|| DEFAULT_UPGRADE_SOCK.to_string());
    let conf = ServerConf {
        threads: cfg.server.threads.max(1),
        daemon,
        pid_file: pid_file.clone(),
        upgrade_sock: upgrade_sock.clone(),
        error_log: cfg.server.error_log.clone(),
        user: cfg.server.user.clone(),
        group: cfg.server.group.clone(),
        grace_period_seconds: cfg.server.grace_period.map(|d| d.as_secs()),
        // 0 would make pingora skip the upstream entirely; validate() rejects it, this keeps
        // a hand-built ServerConf from doing the same.
        max_retries: cfg.server.max_retries.max(1),
        upstream_keepalive_pool_size: cfg.server.upstream_keepalive_pool_size,
        ..ServerConf::default()
    };

    // Who we are taking the listeners from, read before our own pid goes into that file. pingora's
    // handover is push-based on the old side: it sends the descriptors only when it is told to
    // upgrade, and nothing in pingora does the telling -- the supervisor is expected to `SIGQUIT`
    // it (`SIGTERM` shuts it down without sending anything). So `--upgrade` with nothing running
    // would wait for descriptors nobody is going to send, give up after a few seconds and exit;
    // with something running it would wait just as long while the old process served on, both of
    // them oblivious to the fact that the other was waiting.
    let previous = if upgrade && !test {
        upgrade_source(Path::new(&pid_file))
    } else {
        None
    };
    if upgrade && !test && previous.is_none() {
        log::warn!(
            "--upgrade: {} holds no running orbweb, so there is nothing to take listeners from; \
             binding fresh instead",
            pid_file
        );
    }
    let opt = Opt {
        upgrade: previous.is_some(),
        daemon,
        nocapture: false,
        test,
        // orbweb parses its own file; pingora must not try to read it as well.
        conf: None,
    };
    // Pingora's own `--test` exits inside bootstrap before any socket is created, so the
    // preflight that actually catches an unparseable key or a busy port is ours.
    if let Err(errors) = preflight(&cfg, test && !upgrade) {
        return fail(errors);
    }
    // pingora only creates `pid_file` when it daemonizes, and `orbweb reload` has to find us
    // either way — under systemd the process stays in the foreground.
    if !daemon && let Err(e) = write_pid_file(&pid_file) {
        log::warn!(
            "cannot write {}: {e}; `orbweb reload` will not find this process",
            pid_file
        );
    }

    let mut server = Server::new_with_opt_and_conf(Some(opt), conf);
    if let Some(pid) = previous {
        spawn_upgrade_signal(pid, &upgrade_sock);
    }
    // With `--test` pingora exits 0 right after bootstrap.
    server.bootstrap();

    log::info!(
        "config {}: {} listener(s), {} site(s), {} upstream(s), {} thread(s)",
        cfg.path.display(),
        cfg.listen.len(),
        cfg.sites.len(),
        cfg.upstreams.len(),
        server.configuration.threads
    );

    let pools = match build_pools(&cfg, &mut server) {
        Ok(pools) => pools,
        Err(errors) => return fail(errors),
    };

    let limits = Arc::new(Limiters::new());
    // One store for the whole process, sized by `server.cache`. Like the other `server:` settings
    // it is read once: `structural_parts` refuses a reload that changes the budget.
    let cache = match (
        parse_byte_size(&cfg.server.cache.max_bytes),
        parse_byte_size(&cfg.server.cache.max_object_size),
    ) {
        (Ok(max_bytes), Ok(max_object)) => cache::global(max_bytes as usize, max_object as usize),
        // `validate` rejects bad sizes before any service is built, so this arm only keeps the
        // process alive on a configuration that was already reported.
        _ => cache::handle(),
    };
    // One store for every TLS listener: certificates are selected per connection from here, and an
    // ACME renewal that lands in it is serving new bytes on the next handshake without a reload.
    let certs = Arc::new(CertStore::empty());
    // Automatic certificates. The state directory is opened here, at start-up, so a `dir` that
    // cannot be written is a start-up failure naming the path rather than a renewal that silently
    // never happens. `challenges` goes to every listener: the validation request arrives on the
    // plain one, but nothing in the configuration says which of them that is, and answering on a
    // TLS listener too costs nothing.
    let challenges = Arc::new(acme::Challenges::default());
    let acme = match &cfg.server.auto_tls {
        None => None,
        Some(auto) => match acme::Acme::open(
            auto.clone(),
            Arc::clone(&certs),
            Arc::clone(&challenges),
            acme::plan(),
        ) {
            Ok(acme) => Some(Arc::new(acme)),
            Err(e) => return fail(vec![e]),
        },
    };
    acme::publish_plan(&cfg);
    let challenge_answers = acme.as_ref().map(|_| Arc::clone(&challenges));
    let mut admin_acme: Option<Arc<acme::Acme>> = None;
    let mut reloadable: Vec<Arc<ReloadableTable>> = Vec::with_capacity(cfg.listen.len());

    for listen in &cfg.listen {
        let table = match SiteTable::build(&cfg, &listen.id) {
            Ok(table) => Arc::new(ReloadableTable::new(listen.id.clone(), table)),
            Err(errors) => return fail(errors),
        };
        let app = Orbweb::new(
            listen.id.clone(),
            table.clone(),
            pools.clone(),
            limits.clone(),
            cfg.server.access_log.clone(),
            cache,
            challenge_answers.clone(),
        );
        let mut service = http_proxy_service(&server.configuration, app);
        match &listen.tls {
            None => service.add_tcp(&listen.addr),
            Some(tls) => match tls_listener(&listen.id, tls, Arc::clone(&certs)) {
                Ok(settings) => service.add_tls_with_settings(&listen.addr, None, settings),
                Err(e) => return fail(vec![e]),
            },
        }
        log::info!(
            "listen {}: {} site(s) on {} ({})",
            listen.id,
            table.site_count(),
            listen.addr,
            if listen.tls.is_some() { "tls" } else { "plain" }
        );
        server.add_service(service);
        reloadable.push(table);
    }

    // What a handshake can be given, said once at start-up: a site whose name is missing from
    // this count will answer with the listener's own certificate, and `GET /certs` shows it.
    if !certs.is_empty() {
        let store = certs.snapshot();
        let names: Vec<&str> = store.keys().map(String::as_str).collect();
        log::info!(
            "SNI: {} certificate(s) for {}",
            certs.len(),
            names.join(", ")
        );
    }

    // SIGHUP (or `orbweb reload`) swaps these tables and moves the backend pools in place;
    // anything that a running service owns — threads, listeners, TLS material, the set of pools,
    // a pool's algorithm or health check — still needs `orbweb run --upgrade`, which the reload
    // service says when it refuses. The Admin API applies changes through the same `Applier`, so
    // both paths accept exactly the same set of configurations and neither can leave the file and
    // the running state disagreeing.
    let applier = Applier::new(
        cfg.path.clone(),
        reloadable,
        pools.clone(),
        &cfg,
        cfg.server
            .admin
            .as_ref()
            .and_then(|admin| admin.audit_log.clone()),
    );
    server.add_service(background_service(
        "reload",
        ReloadService::new(applier.clone()),
    ));
    // Opt-in poll for out-of-band edits: `orbweb reload` stays the explicit channel, this only
    // removes the need to remember it. Off by default so a configuration manager that owns the
    // files is not raced by a second writer.
    if let Some(interval) = cfg.server.watch_config {
        server.add_service(background_service(
            "config watch",
            ConfigWatcher::new(applier.clone(), interval),
        ));
    }
    // The renewal loop. A background service rather than a timer inside the proxy because it has
    // nothing to do with a request: it wakes, looks at what the plan asks for, and goes back to
    // sleep — and an order that takes two minutes holds no part of the data path while it waits.
    if let Some(acme) = acme {
        server.add_service(background_service(
            "acme",
            acme::AcmeService::new(Arc::clone(&acme)),
        ));
        admin_acme = Some(acme);
    }
    // Opt-in, because the API writes the configuration file: no `server.admin` section, no port.
    if let Some(admin) = &cfg.server.admin {
        server.add_service(background_service(
            "admin",
            AdminService::new(
                admin,
                applier,
                pools,
                Arc::clone(&certs),
                admin_acme,
                limits.clone(),
            ),
        ));
    }
    server.add_service(background_service(
        "maintenance",
        Maintenance {
            limits: limits.clone(),
        },
    ));

    server.run_forever();
}

/// Tell the process we are upgrading from that it may hand its listeners over.
///
/// It cannot be done inline: `Server::bootstrap()` blocks until the descriptors arrive, and they
/// only arrive once the old process has been told to send them, so the signal has to come from a
/// second thread. Signalling early is harmless and signalling late is not -- the sender retries
/// `connect()` for several seconds while this process binds the upgrade socket, and the old process
/// keeps accepting until the handover has actually happened, so nothing is dropped in the meantime.
///
/// The delay is not a guess at when that bind finishes; it is only so the log line below cannot
/// precede `Bootstrap starting` and read as though the signal had gone out first.
fn spawn_upgrade_signal(previous: i32, upgrade_sock: &str) {
    let sock = upgrade_sock.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        match crate::reload::signal_upgrade(previous) {
            Ok(()) => log::info!(
                "upgrading from pid {previous}: it sends its listeners to {sock} and then exits; \
                 a supervisor that prefers to signal it itself should send SIGQUIT, never SIGTERM"
            ),
            Err(e) => log::error!(
                "--upgrade cannot signal pid {previous}: {e}; it keeps the ports and this process \
                 gives up waiting for listeners nobody will send"
            ),
        }
    });
}

/// Record our pid so `orbweb reload` can signal this process.
fn write_pid_file(path: &str) -> std::io::Result<()> {
    if let Some(dir) = Path::new(path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, std::process::id().to_string())
}

/// Periodic upkeep. Buffered access-log lines go to the OS every second, so `tail -f` keeps
/// up and a crash loses at most a second of them; rate limit buckets no client has touched
/// for ten minutes are forgotten once a minute, so a stream of distinct addresses cannot
/// grow the table without bound.
struct Maintenance {
    limits: Arc<Limiters>,
}

/// Longest the shutdown drain keeps flushing after the signal, in case a slow upstream keeps
/// requests finishing forever. Normal drains stop as soon as nothing is buffered.
const DRAIN_WINDOW: Duration = Duration::from_secs(15);

#[async_trait]
impl BackgroundService for Maintenance {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let mut flush = tokio::time::interval(Duration::from_secs(1));
        let mut sweep = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = flush.tick() => logging::files().flush(),
                _ = sweep.tick() => {
                    let dropped = self.limits.rate.evict_idle(Duration::from_secs(600));
                    if dropped > 0 {
                        log::debug!(
                            "limits: forgot {dropped} idle bucket(s), {} left, {} log file(s) open",
                            self.limits.rate.len(),
                            logging::files().len(),
                        );
                    }
                }
            }
        }
        // pingora stops this service at the *start* of shutdown, while the proxy keeps
        // answering for the grace period, and the log registry is a `static` whose `Drop`
        // never runs: without this the last requests of every restart are buffered when the
        // process exits and never reach the file. Flush until the traffic stops, capped in
        // case a slow upstream keeps requests alive, then hand over whatever is left.
        let deadline = tokio::time::Instant::now() + DRAIN_WINDOW;
        while logging::files().dirty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
            logging::files().flush();
        }
        logging::files().flush();
    }
}

/// Fail early on what only a real start-up would trip on: a cert/key pair that does not
/// parse, and with `--test` also a port somebody else already holds.
fn preflight(cfg: &Config, bind: bool) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for l in &cfg.listen {
        if let Some(tls) = &l.tls {
            // The same load the listener does, so `check` reports an unparseable bundle, a key
            // from another certificate, and a certificate that has already expired.
            if let Err(e) = CertPair::from_files(&tls.cert, &tls.key) {
                errors.push(format!("listen {}: tls: {e}", l.id));
            }
        }
        if bind {
            match l.addr.parse::<SocketAddr>() {
                Ok(addr) => {
                    if let Err(e) = std::net::TcpListener::bind(addr) {
                        errors.push(format!("listen {}: bind {addr}: {e}", l.id));
                    }
                }
                Err(e) => errors.push(format!("listen {}: `addr` {}: {e}", l.id, l.addr)),
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// A TLS listener that chooses its certificate per connection.
///
/// `TlsSettings::with_callbacks` builds an acceptor that carries no certificate at all — pingora
/// 0.9.1 gives no setter to merge the two constructors — so the listener's own pair is loaded onto
/// the builder afterwards. It answers clients that send no SNI and any name the store has nothing
/// for, which is the behaviour orbweb had before this existed.
///
/// The pair is also filed in the store under the names printed on it, so a manually configured
/// certificate wins for its own names even after ACME starts issuing into the same store.
fn tls_listener(id: &str, tls: &TlsConfig, store: Arc<CertStore>) -> Result<TlsSettings, String> {
    let pair =
        CertPair::from_files(&tls.cert, &tls.key).map_err(|e| format!("listen {id}: tls: {e}"))?;
    let mut settings = TlsSettings::with_callbacks(Box::new(SniSelector::new(
        id.to_string(),
        Arc::clone(&store),
    )))
    .map_err(|e| format!("listen {id}: tls settings: {e}"))?;
    settings
        .set_certificate_chain_file(&tls.cert)
        .map_err(|e| format!("listen {id}: tls certificate: {e}"))?;
    settings
        .set_private_key_file(&tls.key, SslFiletype::PEM)
        .map_err(|e| format!("listen {id}: tls key: {e}"))?;
    if tls.h2 {
        settings.enable_h2();
    }
    let pair = Arc::new(pair);
    for name in &pair.names {
        if store.lookup(name).is_some() {
            log::debug!("listen {id}: {name} already has a certificate, keeping the first one");
            continue;
        }
        store.insert(name, Arc::clone(&pair));
    }
    Ok(settings)
}

fn fail(errors: Vec<String>) -> ExitCode {
    for e in &errors {
        eprintln!("orbweb: {e}");
    }
    ExitCode::FAILURE
}

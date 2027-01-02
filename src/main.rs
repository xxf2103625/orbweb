//! orbweb — a pingora-based, nginx-like reverse proxy.
//!
//! `orbweb check` validates a configuration, `orbweb run` serves it.

mod access;
mod account;
mod acme;
mod admin;
mod aiproxy;
mod auth;
mod cache;
mod config;
mod configdocs;
mod cors;
mod dns;
mod edit;
mod filecache;
mod fswatch;
mod limits;
mod live;
mod logger;
mod logging;
mod metrics;
mod mime;
mod nginx;
mod onexit;
mod pool;
mod proxy;
mod reload;
mod router;
mod session;
mod socket_activation;
mod split;
mod staticfile;
mod tls;
mod tlsalpn;
mod trace;
mod ui;

/// A proxy allocates per request, and how much that costs decides the throughput it can offer:
/// pingora's case-preserving header map takes a `Bytes` and a `HeaderName` for every header name it
/// is given, so one proxied request writes a dozen small blocks and frees them again. The system
/// allocator serialises that on locks shared with the other worker threads, which is where the gap
/// to nginx (whose per-request pool almost never calls `malloc`) opens up. mimalloc keeps a free
/// list per thread and takes no lock for blocks this size. The price is resident memory: the same
/// build with the system allocator sits 11 MiB lower at startup and 10 MiB lower after a load, and
/// serves 7% fewer keepalive requests. Both numbers are in TODO 6.2, and so is the mimalloc option
/// that looked like a way to have both (`mi_option_purge_delay = 0`) and cost a 25x P99 tail instead
/// -- measured at 4 workers, where it turned a 1.1 ms tail into 29.8 ms.
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use clap::{Parser, Subcommand};
use pingora::apps::HttpServerOptions;
use pingora::listeners::tls::TlsSettings;
use pingora::listeners::{L4BufferSettings, ListenerConfig};
use pingora::prelude::{Opt, Server, background_service};
use pingora::protocols::http::v2::server::default_h2_options;
use pingora::proxy::http_proxy_service;
use pingora::server::ShutdownWatch;
use pingora::server::configuration::ServerConf;
use pingora::services::background::BackgroundService;

use crate::admin::AdminService;
use crate::config::{
    Config, DEFAULT_CONNECTION_READ_BUFFER, DEFAULT_PID_FILE, DEFAULT_UPGRADE_SOCK,
    HEADER_COUNT_HEADROOM, HEADER_PARSE_HEADROOM, TlsConfig, byte_size,
};
use crate::limits::{Limiters, MAX_BUCKETS};
use crate::pool::{Pools, build_pools};
use crate::proxy::Orbweb;
use crate::reload::{
    Applier, ConfigWatcher, ReloadService, ReloadableTable, check_upgrade_sock, handover_begins,
    handover_phase, signal_reload, sock_inode, upgrade_lock, upgrade_receiver_ready,
    upgrade_sock_exposure, upgrade_source,
};
use crate::router::SiteTable;
use crate::tls::{
    AlpnPicker, CertPair, CertStore, Origin, SniSelector, apply_client_auth, install_site_certs,
};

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
        /// Take listening sockets over from a running instance (Linux only).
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
    /// Read an nginx configuration, draft the orbweb one, and name everything that did not
    /// translate. Offline: it reads files, nothing else.
    FromNginx {
        /// The nginx configuration to read (`include` is followed).
        file: PathBuf,
        /// Where to write the draft; omitted means stdout.
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Exit non-zero when anything was left untranslated or differs.
        #[arg(long)]
        strict: bool,
    },
}

fn main() -> ExitCode {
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
        Command::FromNginx { file, out, strict } => cmd_from_nginx(&file, out.as_deref(), strict),
    }
}

/// `from-nginx`: the draft goes to stdout (or `--out`), the report goes to stderr, so
/// `orbweb from-nginx /etc/nginx/nginx.conf -o orbweb.yaml` leaves the two apart and
/// `orbweb check -c orbweb.yaml` can be run straight after it.
fn cmd_from_nginx(file: &Path, out: Option<&Path>, strict: bool) -> ExitCode {
    let text = match std::fs::read_to_string(file) {
        Ok(t) => t,
        Err(e) => return fail(vec![format!("{}: {e}", file.display())]),
    };
    let nodes = match nginx::parse(&text, &file.display().to_string()) {
        Ok(n) => n,
        Err(e) => return fail(vec![e]),
    };
    let base = file.parent().unwrap_or_else(|| Path::new("."));
    let mut problems: Vec<String> = Vec::new();
    let nodes = nginx::expand_includes(
        nodes,
        base,
        &|p| std::fs::read_to_string(p).ok(),
        &file.display().to_string(),
        &mut problems,
    );
    let draft = nginx::translate(&nodes, &file.display().to_string());
    let yaml = draft.yaml.clone();
    let written = match out {
        Some(path) => {
            if let Err(e) = std::fs::write(path, yaml) {
                return fail(vec![format!("{}: {e}", path.display())]);
            }
            path.display().to_string()
        }
        None => {
            print!("{yaml}");
            "stdout".to_string()
        }
    };
    let label = file.display().to_string();
    let report = draft.report(&label);
    for p in &problems {
        eprintln!("orbweb: {p}");
    }
    if !report.is_empty() {
        eprint!("{report}");
    }
    let uns = draft.count(nginx::Kind::Unsupported);
    let dif = draft.count(nginx::Kind::Differs);
    eprintln!(
        "orbweb: 草稿写到 {written};{} 个站点、翻出 {} 条指令,未支持 {uns} 条、语义差异 {dif} 条{}",
        draft.sites,
        draft.mapped,
        if problems.is_empty() {
            String::new()
        } else {
            format!(
                ",include 侧另有 {} 条(读不到、成环或层数到线)",
                problems.len()
            )
        }
    );
    if strict && (uns + dif + problems.len() > 0) {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn cmd_check(path: &Path) -> ExitCode {
    config::say_warnings_on_stdout();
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
    if let Some(warning) = upgrade_sock_exposure(Path::new(&upgrade_sock_path(&cfg))) {
        println!("{warning}");
    }
    // 类型表也是配置的一部分,而且它不在 YAML 里,是最容易「改了却没生效」的一片:`check` 直接说清
    // 现在用的是哪个文件、里面有多少个扩展名,改文件的人不必猜。
    println!(
        "mime types  {}  ({} extension(s))",
        match cfg.mime.origin.as_deref() {
            Some(p) => p.display().to_string(),
            None => "compiled into the binary".to_string(),
        },
        cfg.mime.count()
    );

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
    config::say_warnings_on_stdout();
    let cfg = match Config::load(path) {
        Ok(cfg) => cfg,
        Err(errors) => return fail(errors),
    };
    // 信号送达不等于配置被应用:运行进程先在入口文件旁边写一个 probe 校验新配置,目录写不进去
    // 就整次被拒。这一步失败是注定的,那就在这里退非零,而不是让人去 error log 里找。
    if let Some(problem) = config::write_probe_error(&cfg.path) {
        return fail(vec![format!(
            "{}: {problem}; the running process validates a reload by writing a probe file next to \
             the entry file, so it would refuse this one — `orbweb reload` exiting 0 only ever \
             meant the signal arrived",
            cfg.path.display()
        )]);
    }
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

/// Bring the configuration up: refuse what cannot work, bootstrap pingora, build one proxy service
/// per listener plus the background services, then hand the process over.
///
/// The order is the order these things have to happen in, and each step is a function of its own
/// because the list is long: the pid file has to exist before pingora may daemonize, the parts
/// every service shares have to exist before any of them is built, and the site certificates have
/// to be filed before the first handshake and before the warning that asks the store what is
/// missing. Nothing here decides policy -- every step validates something and refuses to start the
/// process rather than serve a configuration it cannot honour.
fn cmd_run(path: &Path, daemon: bool, upgrade: bool, test: bool) -> ExitCode {
    // A typo in the entry file used to be enough to leave the proxy down until somebody fixed it.
    // When a configuration that this program started with successfully is snapshotted next to the
    // entry file (`<entry>.last-good/`, refreshed on every apply that succeeded), start from that
    // instead: serving yesterday's configuration beats serving nothing, and the console, the log and
    // `/status` all say that the file on disk is not what is running.
    let (cfg, fell_back) = match Config::load(path) {
        Ok(cfg) => (Arc::new(cfg), None),
        // `--test` promises one thing: parse the TLS material, bind every listener, exit. Consulting
        // the snapshot directory is not part of that, and on a broken entry file it buried the parse
        // error the operator came to read under a second complaint about a missing snapshot.
        Err(errors) if test => return fail(errors),
        Err(errors) => match reload::load_last_good(path) {
            Ok(good) => {
                let dir = reload::last_good_dir(path);
                println!(
                    "orbweb: 入口配置 {} 起不来:{}",
                    path.display(),
                    errors.join("; ")
                );
                println!(
                    "orbweb: 改用上一次能正常启动的配置(缓存 {}),先把 {} 修好再 `orbweb reload`",
                    dir.display(),
                    path.display()
                );
                log::error!(
                    "entry {}: {}; starting from the last good configuration in {}",
                    path.display(),
                    errors.join("; "),
                    dir.display()
                );
                (Arc::new(good), Some(dir))
            }
            Err(missing) => return fail(errors.into_iter().chain(missing).collect()),
        },
    };

    // 替换模式的密钥只从进程环境读,少一个值就不能起:要么退化成匿名转发,要么把客户端密钥原样
    // 发给上游 —— 两种都是「看起来配好了,凭据走错了方向」。`orbweb check` 对这种情况只报警告
    // (预检不该依赖进程环境,和它不查 DNS 同一个理由),拒绝发生在这里。
    let missing_keys = cfg.ai_key_env_missing();
    if !missing_keys.is_empty() {
        return fail(missing_keys);
    }

    // The ring behind `GET /logs` and `GET /logs/stream` is the control API's only reader, so with no
    // `server.admin` configured every line that goes into it is a lock and an allocation that nobody
    // can ever read back. Decided once here, because the answer cannot change without a restart.
    live::set_enabled(cfg.server.admin.is_some());

    // Pingora's listener descriptor handoff is available only on Linux.
    if upgrade && !cfg!(target_os = "linux") {
        return fail(vec![
            "--upgrade hands listening sockets to the new process, which pingora supports on Linux only"
                .to_string(),
        ]);
    }

    let daemon = cfg.server.daemon || daemon;
    warn_daemon_only(&cfg, daemon);

    // Where the handover socket sits is a security property of the environment, not of the
    // configuration text, so it is said here -- where the process is about to use it -- rather than
    // from `Config::validate`, which every unit test and every reload also runs through.
    if let Some(warning) = upgrade_sock_exposure(Path::new(&upgrade_sock_path(&cfg))) {
        log::warn!("{warning}");
    }
    let launch = match plan_launch(&cfg, daemon, upgrade, test) {
        Ok(launch) => launch,
        Err(errors) => return fail(errors),
    };
    let mut server = Server::new_with_opt_and_conf(Some(launch.opt), launch.conf);
    // A supervisor that holds the listening sockets for us (systemd's socket unit) changes what
    // "restart" costs: the port stays open while the old process drains, so the gap the new
    // process would otherwise leave is absorbed by the kernel's accept queue instead of turning
    // into refused connections. Taking the handed-over descriptors has to happen before
    // `bootstrap()`, and before pingora prunes the addresses no service claims.
    let seeded = seed_inherited_listeners(&mut server, &cfg, upgrade);
    if let Some(conflict) = seeded.fatal {
        return fail(vec![conflict]);
    }
    // Serialize the receiver until bootstrap has consumed the inherited descriptors.
    let handover_lock = launch.handover_lock;
    if let Some(pid) = launch.previous {
        let sock_before = sock_inode(Path::new(&launch.upgrade_sock));
        handover_begins(pid);
        watch_handover_phases(&server);
        spawn_upgrade_signal(pid, &launch.upgrade_sock, sock_before);
    }
    // The grace period used to be a fixed sleep, so an idle stop waited the whole `grace_period`
    // and a stream that never ends was cut at the end of it anyway. pingora now asks this gate
    // instead: leave as soon as no request is owed an ending, still capped by `grace_period`.
    // `docs/16-restart-semantics.md`.
    pingora::server::set_drain_gate(std::sync::Arc::new(crate::onexit::drain_busy));
    // With `--test` pingora exits 0 right after bootstrap.
    server.bootstrap();
    if !daemon {
        let pid_file = cfg.server.pid_file.as_deref().unwrap_or(DEFAULT_PID_FILE);
        if let Err(e) = write_pid_file(pid_file) {
            log::warn!("cannot write {pid_file}: {e}; `orbweb reload` will not find this process");
        }
    }
    drop(handover_lock);

    log::info!(
        "config {}: {} listener(s), {} site(s), {} upstream(s), {} thread(s)",
        cfg.path.display(),
        cfg.listen.len(),
        cfg.sites.len(),
        cfg.upstreams.len(),
        server.configuration.threads
    );

    // Mutable because the renewal loop's service takes its half out of the inventory.
    let mut shared = match Shared::build(&cfg, &mut server) {
        Ok(shared) => shared,
        Err(errors) => return fail(errors),
    };
    // From here the error log rides the writer thread too -- the thread was spawned after
    // `bootstrap`'s daemonization fork, so it survives into the serving process -- and the
    // exit registry gets the same handle, so the last lines of a graceful stop or an upgrade
    // handover reach the files instead of dying in a queue `process::exit` never drains.
    logger::attach(Arc::clone(&shared.logs));
    onexit::register(Arc::new(logging::LogDrain::new(Arc::clone(&shared.logs))));
    // 追踪的导出线程同一条路子:停机时先把队列里剩下的交出去再收线程,交不出去就丢 ——
    // 追的东西不值一次卡住的退出。没开追踪时这一条什么都不做。
    if cfg.server.trace.as_ref().is_some_and(|t| t.enabled) {
        onexit::register(Arc::new(trace::TraceDrain));
    }
    let reloadable = match build_listeners(&mut server, &cfg, &shared) {
        Ok(reloadable) => reloadable,
        Err(errors) => return fail(errors),
    };
    log_sni(&shared.certs);

    // SIGHUP (or `orbweb reload`) swaps these tables and moves the backend pools in place;
    // anything that a running service owns — threads, listeners, TLS material, the set of pools,
    // a pool's algorithm or health check — still needs `orbweb run --upgrade`, which the reload
    // service says when it refuses. The Admin API applies changes through the same `Applier`, so
    // both paths accept exactly the same set of configurations and neither can leave the file and
    // the running state disagreeing.
    let applier = Applier::new(
        cfg.path.clone(),
        reloadable,
        shared.pools.clone(),
        Arc::clone(&shared.certs),
        shared.logs.clone(),
        &cfg,
        cfg.server
            .admin
            .as_ref()
            .and_then(|admin| admin.audit_log.clone()),
    );
    match fell_back {
        // Running on the snapshot: the entry file is the broken one, so it must not overwrite the
        // copy that is saving this process' life.
        Some(dir) => applier.note_fallback(dir),
        // `apply` only ever runs for a *change*, so the configuration the process started with has
        // to be snapshotted here -- it is the thing a bad start afterwards falls back to.
        None => {
            if let Err(why) =
                reload::write_last_good_checked(path, &reload::config_paths(&cfg, path), &cfg)
            {
                log::warn!("上一次能用的配置没写全({why})");
            }
        }
    }
    add_background_services(&mut server, &cfg, applier, &mut shared, seeded.admin_fd);

    server.run_forever();
}

/// Keys that only take effect in one mode: saying so once at start-up beats a configuration that
/// looks applied and is not.
fn warn_daemon_only(cfg: &Config, daemon: bool) {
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
}

/// How this process comes up: pingora's own `Opt`, our `ServerConf`, the instance we would take
/// listeners from, and the socket those descriptors arrive on.
struct Launch {
    opt: Opt,
    conf: ServerConf,
    /// The instance we are upgrading from, once we know there is one.
    previous: Option<i32>,
    upgrade_sock: String,
    /// Held while the handover window is open, so a second `--upgrade` cannot start alongside this
    /// one. Dropped as soon as our receiving end has run.
    handover_lock: Option<std::fs::File>,
}

/// The handover socket this configuration will use: the configured path, or the default. Both ends
/// of a handover have to name the same path, so the default lives in one place rather than being
/// spelled out at each use.
fn upgrade_sock_path(cfg: &Config) -> String {
    cfg.server
        .upgrade_sock
        .clone()
        .unwrap_or_else(|| DEFAULT_UPGRADE_SOCK.to_string())
}

/// Pingora takes both shutdown budgets in **whole seconds**, and the direction of the rounding is
/// the whole point: truncating `500ms` gives `0`, which to pingora means "skip the wait entirely" --
/// the same value an operator writes to say "do not wait at all". A sub-second setting would then
/// switch off the mechanism it exists to configure. Rounding up keeps `0` the only way to ask for no
/// wait, and never waits more than a second longer than written.
fn whole_seconds(d: Duration) -> u64 {
    let whole = d.as_secs();
    if d.subsec_nanos() == 0 {
        whole
    } else {
        whole + 1
    }
}

fn plan_launch(
    cfg: &Config,
    daemon: bool,
    upgrade: bool,
    test: bool,
) -> Result<Launch, Vec<String>> {
    let pid_file = cfg
        .server
        .pid_file
        .clone()
        .unwrap_or_else(|| DEFAULT_PID_FILE.to_string());
    let upgrade_sock = upgrade_sock_path(cfg);
    let conf = ServerConf {
        threads: cfg.server.threads.max(1),
        daemon,
        pid_file: pid_file.clone(),
        upgrade_sock: upgrade_sock.clone(),
        error_log: cfg.server.error_log.clone(),
        user: cfg.server.user.clone(),
        group: cfg.server.group.clone(),
        grace_period_seconds: cfg.server.grace_period.map(whole_seconds),
        // The runtime teardown wait is the exit drain's budget, not the request drain's: pingora
        // defaults it to 5 s, which would outlast `onexit` (or be outlasted by it, depending on the
        // day) and abort the log flush mid-write. One number for both, from `shutdown_drain`.
        graceful_shutdown_timeout_seconds: Some(whole_seconds(
            cfg.server.shutdown_drain.unwrap_or(Duration::from_secs(2)),
        )),
        // 0 would make pingora skip the upstream entirely; validate() rejects it, this keeps
        // a hand-built ServerConf from doing the same.
        max_retries: cfg.server.max_retries.max(1),
        upstream_keepalive_pool_size: cfg.server.upstream_keepalive_pool_size,
        // pingora reads each pair and disables its offload when either half is missing, and `check`
        // has already refused a section that names no threads.
        upstream_connect_offload_threadpools: cfg.server.upstream_connect_offload.map(|o| o.pools),
        upstream_connect_offload_thread_per_pool: cfg
            .server
            .upstream_connect_offload
            .map(|o| o.threads),
        downstream_tls_offload_threadpools: cfg.server.downstream_tls_offload.map(|o| o.pools),
        downstream_tls_offload_thread_per_pool: cfg
            .server
            .downstream_tls_offload
            .map(|o| o.threads),
        ..ServerConf::default()
    };

    // Who we are taking the listeners from, read before our own pid goes into that file. pingora's
    // handover is push-based on the old side: it sends the descriptors only when it is told to
    // upgrade, and nothing in pingora does the telling -- the supervisor is expected to `SIGQUIT`
    // it (`SIGTERM` shuts it down without sending anything). So `--upgrade` with nothing running
    // would wait for descriptors nobody is going to send, give up after a few seconds and exit;
    // with something running that never sends, it waits just as long while the old process keeps
    // serving (the wait says what it is waiting for now -- see `transfer_fd` -- but it still ends
    // with this process not starting). Either way the outcome is decided by this read, so read it.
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
    // A handover we cannot finish is worse than one we refuse to start: by the time the receiving
    // end fails, the old process is already draining. Refuse first -- and refuse before our own pid
    // goes into the pid file, so a refusal leaves nothing pointing at a process that never came up.
    let handover_lock = if upgrade && !test {
        if let Err(e) = check_upgrade_sock(Path::new(&upgrade_sock)) {
            return Err(vec![e]);
        }
        match upgrade_lock(Path::new(&upgrade_sock)) {
            Ok(lock) => Some(lock),
            Err(e) => return Err(vec![e]),
        }
    } else {
        None
    };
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
    //
    // Probe the ports whenever *this* process is the one that will bind them. Finding out later
    // costs 30 seconds and ends badly: pingora's bind loop retries `EADDRINUSE` once a second for
    // 30 tries (`listeners/l4.rs`), then `start_service` -- which returns `()`, so it has nothing to
    // return the error to -- gives up in a service thread while the rest of the process goes on
    // holding the pid file and serving nothing. Waiting cannot help: the holder is alive and nobody
    // is going to stop it, and the case where waiting *does* help (a predecessor that is on its way
    // out) is the handover, which is the one case we must not probe -- those ports are supposed to
    // be held, by the process about to hand the descriptors over. So: no probe when `--upgrade`
    // found a predecessor, none for `--test --upgrade`, and none under socket activation, where the
    // supervisor holds the addresses and the listener does not bind them (see the inherited-fd
    // matching below). The probe is a plain bind, which mirrors the real one: orbweb never sets
    // `so_reuseport`, so a port another orbweb is listening on is refused here exactly as it would
    // be refused 30 seconds later. A renamed copy of this binary (`orbweb.prev-*`) is not "the same
    // program" as the running one (`reload::same_program` compares file names), so it declines the
    // handover and lands here instead.
    let activating = !socket_activation::collect().is_empty();
    let probe_ports = !activating && previous.is_none() && !(test && upgrade);
    if let Err(mut errors) = preflight(cfg, probe_ports) {
        // Only for a port that is actually held: `preflight` reports a bind failure as
        // `listen <id>: bind <addr>: …`, and the rest of what it can find (a certificate that will
        // not parse) needs a different piece of advice.
        if probe_ports && !test && errors.iter().any(|e| e.contains(": bind ")) {
            errors.push(if upgrade {
                format!(
                    "--upgrade: nothing was taken over from {}, and binding fresh is not possible \
                     while another process holds the listener. Stop that process first, or run this \
                     binary under the same file name as the running one so the listeners can be \
                     handed over.",
                    pid_file
                )
            } else {
                "another process is already serving these ports: stop it (or move this one's \
                 `listen[].addr`) before starting."
                    .to_string()
            });
        }
        return Err(errors);
    }
    Ok(Launch {
        opt,
        conf,
        previous,
        upgrade_sock,
        handover_lock,
    })
}

/// The parts every service shares, allocated once before any of them is built.
///
/// This is what makes `server.cache`, `server.file_cache`, `server.auto_tls` and `server.admin`
/// `--upgrade` settings instead of reload ones: they are sized, opened and bound here, with the
/// process, and a reload cannot move them -- `structural_parts` refuses them by name rather than
/// answering `200` and carrying on with the old ones.
struct Shared {
    pools: Arc<Pools>,
    limits: Arc<Limiters>,
    logs: Arc<logging::LogFiles>,
    cache: Option<&'static dyn cache::Store>,
    cache_epoch: Option<String>,
    certs: Arc<CertStore>,
    /// Only `Some` when `server.auto_tls` is configured: the map a CA's validation request is
    /// answered from, read by every listener because nothing in the configuration says which of
    /// them the CA will be pointed at.
    challenge_answers: Option<Arc<acme::Challenges>>,
    alpn_answers: Arc<tlsalpn::Answers>,
    /// The renewal loop's half: taken out of here when its service is built.
    acme: Option<Arc<acme::Acme>>,
}

impl Shared {
    fn build(cfg: &Config, server: &mut Server) -> Result<Shared, Vec<String>> {
        let pools = build_pools(cfg, server)?;
        let limits = Arc::new(Limiters::new());
        // One writer thread for the process, handed to whoever logs or rotates: every listener's
        // proxy, the reloader (logrotate) and the exit drain (`onexit`). Spawned here because
        // `bootstrap`'s daemonization fork has already happened -- a thread born before it would
        // not survive -- and `server.log_flush` sets how long a buffered line may wait for a
        // disk that busy traffic keeps the queue from ever draining.
        let logs = logging::spawn(cfg.server.log_flush);
        // 追踪:`server.trace.enabled` 才起线程。起了之后 `trace::handle()` 就不再是 None,
        // 请求路径上多出来的只有一次 `Option::is_some` 与一次原子读 —— 不开追踪的进程,
        // 一个字节都不多写,也不给后端的请求加一个头。
        if let Some(t) = cfg.server.trace.as_ref().filter(|t| t.enabled) {
            trace::spawn(t);
            log::info!(
                "追踪已开:采样 {}%,导出到 {}",
                (t.sample_ratio * 100.0).round(),
                t.endpoint
            );
        }
        // One store for the whole process, sized by `server.cache`, on the medium that key names:
        // memory, or the files under `server.cache.dir`. Like the other `server:` settings it is read
        // once: `structural_parts` refuses a reload that changes either.
        let cache = match (
            byte_size("server.cache", "max_bytes", &cfg.server.cache.max_bytes),
            byte_size(
                "server.cache",
                "max_object_size",
                &cfg.server.cache.max_object_size,
            ),
        ) {
            (Ok(max_bytes), Ok(max_object)) => cache::global(
                max_bytes as usize,
                max_object as usize,
                &cfg.server.cache.dir,
            )
            .map_err(|e| vec![e])?,
            // `validate` rejects bad sizes before any service is built, so this arm only keeps the
            // process alive on a configuration that was already reported.
            _ => cache::handle(),
        };
        // Allocate only for the configuration actually parsed, including a last-good fallback.
        // This happens after opening the store and never in `check`.
        let cache_epoch = cache::load_generation(cfg).map_err(|e| vec![e])?;
        // The static path's byte cache, same shape and same reason: one process-wide allocation read
        // when the services are built, so its budget is a `--upgrade` setting too. Absent means the
        // static path keeps doing `open`+`fstat`+`read` per request, which is what it did before the
        // key existed and what the freshness-obsessed get to keep.
        if let Some(raw) = cfg.server.file_cache.as_deref()
            && let Ok(max_bytes) = byte_size("server", "file_cache", raw)
        {
            // Building the table is the whole job: the static path finds it through `handle()`.
            filecache::global(max_bytes as usize);
        }
        // One store for every TLS listener: certificates are selected per connection from here, and an
        // ACME renewal that lands in it is serving new bytes on the next handshake without a reload.
        let certs = Arc::new(CertStore::empty());
        // Automatic certificates. The state directory is opened here, at start-up, so a `dir` that
        // cannot be written is a start-up failure naming the path rather than a renewal that silently
        // never happens. `challenges` goes to every listener: the validation request arrives on the
        // plain one, but nothing in the configuration says which of them that is, and answering on a
        // TLS listener too costs nothing.
        let challenges = Arc::new(acme::Challenges::default());
        // Same arrangement for TLS-ALPN-01: the CA dials the TLS listener, so that listener's
        // callbacks read this map, and only the order that published an answer takes it away again.
        let alpn_answers = Arc::new(tlsalpn::Answers::default());
        let acme = match &cfg.server.auto_tls {
            None => None,
            Some(auto) => match acme::Acme::open(
                auto.clone(),
                Arc::clone(&certs),
                Arc::clone(&challenges),
                Arc::clone(&alpn_answers),
                acme::plan(),
            ) {
                Ok(acme) => Some(Arc::new(acme)),
                Err(e) => return Err(vec![e]),
            },
        };
        acme::publish_plan(cfg);
        let challenge_answers = acme.as_ref().map(|_| Arc::clone(&challenges));
        // `sites[].tls`: certificates someone else issued, filed under the site's own names. Before the
        // listeners are built, so the first handshake already resolves them, and before the "no
        // certificate for ..." warning below, which asks this store what is missing.
        install_site_certs(cfg, &certs)?;
        Ok(Shared {
            pools,
            limits,
            logs,
            cache,
            cache_epoch,
            certs,
            challenge_answers,
            alpn_answers,
            acme,
        })
    }
}

/// One pingora proxy service per configured listener, plus the tables those services read on every
/// request and the reloader later swaps.
fn build_listeners(
    server: &mut Server,
    cfg: &Config,
    shared: &Shared,
) -> Result<Vec<Arc<ReloadableTable>>, Vec<String>> {
    // Names on their way to being issued. `auto_tls` sits on whichever half of a split site answers
    // the CA -- often the plaintext one -- so judging by the site that owns *this* listener would
    // warn about names whose certificate is being ordered right now.
    let issuing: std::collections::BTreeSet<String> = cfg
        .sites
        .iter()
        .filter(|site| site.enabled && site.auto_tls)
        .flat_map(|site| site.server_names.iter())
        .map(|name| router::normalize_host(name).into_owned())
        .collect();
    let being_issued = |name: &str| {
        let name = router::normalize_host(name).into_owned();
        issuing.contains(&name)
            || name
                .split_once('.')
                .is_some_and(|(_, parent)| issuing.contains(&format!("*.{parent}")))
    };
    let mut reloadable: Vec<Arc<ReloadableTable>> = Vec::with_capacity(cfg.listen.len());
    // Each service is told its own thread count: left alone, pingora would build `conf.threads`
    // workers *per service* (server/mod.rs gives a service
    // `service.threads().unwrap_or(conf.threads)`, and `http_proxy_service` leaves it `None`), which
    // is threads × listeners of both CPU demand and resident memory. `Config::worker_shares` honours
    // a per-listener `threads:` and splits whatever it leaves over the rest.
    let shares = cfg.worker_shares();

    for (idx, listen) in cfg.listen.iter().enumerate() {
        let sites = SiteTable::build(cfg, &listen.id)?;
        if let Some(epoch) = shared.cache_epoch.as_deref() {
            sites
                .set_cache_epoch(epoch)
                .map_err(|e| vec![e.to_string()])?;
        }
        let table = Arc::new(ReloadableTable::new(
            listen.id.clone(),
            listen.addr.clone(),
            sites,
            listen.tls.is_some(),
            listen.tls.as_ref().is_some_and(|tls| tls.h2),
            // Carried so `/status` can report the thread count this runtime actually has.
            shares[idx],
        ));
        let app = Orbweb::new(
            listen.id.clone(),
            table.clone(),
            shared.limits.clone(),
            cfg.server.access_log.clone(),
            shared.cache,
            shared.challenge_answers.clone(),
            shared.logs.clone(),
            cfg.server.keepalive_time,
            cfg.max_request_header_size(),
            cfg.max_request_headers(),
        );
        let mut service = http_proxy_service(&server.configuration, app);
        service.threads = Some(shares[idx]);
        // The request cap is per service, and pingora leaves it unset: without this a downstream
        // connection is only ever closed by the client, and the memory it holds between requests goes
        // with it. `0` in the configuration asks for pingora's own no-limit behaviour.
        let app = service
            .app_logic_mut()
            .expect("the proxy service was just built and still holds its app");
        // `HttpServerOptions` is `#[non_exhaustive]`, so it is filled in from its default.
        let mut options = HttpServerOptions::default();
        options.downstream_header_timeout = Some(cfg.server.downstream_header_timeout);
        options.downstream_body_timeout = Some(cfg.server.downstream_body_timeout);
        options.downstream_write_timeout = Some(cfg.server.downstream_write_timeout);
        options.downstream_idle_timeout = Some(cfg.server.downstream_idle_timeout);
        options.h2_idle_timeout = Some(cfg.server.downstream_idle_timeout);
        // pingora counts reuses still allowed and decrements when the connection is handed to the
        // next request, so a limit of N there serves N + 1 requests; `tmp/m2_check.sh` pins that. The
        // configuration counts requests, like nginx's `keepalive_requests`, hence the one apart.
        options.keepalive_request_limit = match cfg.server.keepalive_requests {
            0 => None,
            requests => Some(requests.saturating_sub(1)),
        };
        // The header cap the *parser* enforces is one headroom above the limit the proxy answers:
        // a header refused while it is still being read has no request behind it, so it would get
        // pingora's bare `400` and write nothing in the access log. Read a little further and the
        // limit is answered by `request_filter` as `431`, with the line that says who asked.
        let parse_cap = cfg
            .max_request_header_size()
            .saturating_add(HEADER_PARSE_HEADROOM);
        options.max_header_size = Some(parse_cap as usize);
        // 字段个数同理:解析器多读 [`HEADER_COUNT_HEADROOM`] 格,超限那一发才活得到 `request_filter`
        // 的 431。vendored 解析器的槽位数组超过内联上限就改走堆上数组(见 WORKLOG 6.134)。
        options.max_request_headers = Some(
            cfg.max_request_headers()
                .saturating_add(HEADER_COUNT_HEADROOM),
        );
        app.server_options = Some(options);
        // Same ceiling on the h2 side, where the equivalent knob is the decoded header-list limit:
        // left at pingora's 64 KiB, an h2 client whose headers pass the configured limit would be
        // reset by the protocol layer before any status could be written.
        //
        // What that buys and costs, since h2 has no slot array to bound: h2 accounts each field as
        // `name + value + 32` bytes, so this byte ceiling *is* h2's field-count ceiling -- with the
        // default 1 MiB policy about 34 000 fields, against h1's 320 parser slots. `request_filter`
        // still answers `431` at the configured count on both protocols, but on h2 it runs after the
        // map exists, so a peer can make us build a long list before we refuse it; the bound on that
        // is this ceiling times the concurrent-stream cap, and both halves have a key now --
        // `server.max_request_header_size` for the ceiling, `server.h2_max_concurrent_streams` for
        // the cap. Raising the byte policy raises the bound too, which is why the byte number is the
        // one to think about, not the field count.
        //
        // The RSS behind that bound sits above the bytes on the wire. Measured (Linux container,
        // release build, one TLS connection holding 100 streams open against a slow origin, RSS peak
        // minus baseline): 100 x 8 KiB header blocks +4 160 KiB, the same 100 streams with a tiny
        // header +1 464 KiB -- so ~2 700 KiB is attributable to 800 KiB of header bytes, about 3.4x.
        // At the default ceiling that is a few hundred MiB of RSS on one connection before the 431
        // goes out (linear extrapolation from that one point, not a measurement at the ceiling).
        // nginx's h2 defaults are 32 KiB per request list x 128 streams = 4 MiB on the wire.
        let mut h2 = default_h2_options();
        h2.max_header_list_size(parse_cap as u32);
        // `SETTINGS_MAX_CONCURRENT_STREAMS` for every h2 connection on this listener. Passing the
        // default back is a no-op on the wire: `default_h2_options` already advertises 100.
        h2.max_concurrent_streams(cfg.h2_max_concurrent_streams());
        app.h2_options = Some(h2);
        // `ListenerConfig` rather than `add_tcp`/`add_tls_with_settings` because it is the only way
        // in to the per-connection L4 buffer: pingora sizes it when the connection is initialised
        // (`UninitializedStream::handshake` -> `set_buffer`) and the stream keeps it while the
        // connection lives.
        let mut endpoint = ListenerConfig::tcp(&listen.addr);
        // `check` has already run this string through the same parser, so a failure here means the
        // two drifted apart.
        let at = format!("listen `{}`", listen.id);
        let read_buffer = match &listen.connection_read_buffer {
            Some(raw) => match byte_size(&at, "connection_read_buffer", raw) {
                Ok(bytes) => bytes,
                Err(e) => return Err(vec![e]),
            },
            None => DEFAULT_CONNECTION_READ_BUFFER as u64,
        };
        endpoint = endpoint.l4_buffer(L4BufferSettings::default().read(read_buffer as usize));
        match &listen.tls {
            None => service.add_listener(endpoint),
            Some(tls) => match tls_listener(
                &listen.id,
                tls,
                Arc::clone(&shared.certs),
                Arc::clone(&shared.alpn_answers),
            ) {
                Ok(mut settings) => {
                    // A no-op unless `server.downstream_tls_offload` is configured: pingora only
                    // applies the pair when this is called, not when the settings are built.
                    settings.set_offload_threadpool_from_server_conf(&server.configuration);
                    service.add_listener(endpoint.tls(settings))
                }
                Err(e) => return Err(vec![e]),
            },
        }
        // On a TLS listener a name with no certificate is a handshake that fails, so say which
        // names those are before a browser does. Names an `auto_tls` site claims are left out: they
        // are on their way to being issued, and `GET /certs` already reports what is pending.
        if listen.tls.is_some() {
            let bare: Vec<&str> = cfg
                .sites
                .iter()
                .filter(|site| site.enabled)
                .filter(|site| site.listen.iter().any(|l| l == &listen.id))
                .flat_map(|site| site.server_names.iter().map(String::as_str))
                .filter(|name| {
                    !name.starts_with('~')
                        && shared.certs.lookup(name).is_none()
                        && !being_issued(name)
                })
                .collect();
            if !bare.is_empty() {
                log::warn!(
                    "listen {}: no certificate for {} -- a handshake for those names fails until \
                     one is issued (POST /certs/issue)",
                    listen.id,
                    bare.join(", ")
                );
            }
        }
        log::info!(
            "listen {}: {} site(s) on {} ({}), {} worker thread(s)",
            listen.id,
            table.site_count(),
            listen.addr,
            if listen.tls.is_some() { "tls" } else { "plain" },
            shares[idx]
        );
        server.add_service(service);
        reloadable.push(table);
    }
    Ok(reloadable)
}

/// What a handshake can be given, said once at start-up: a site whose name is missing from
/// this count will answer with the listener's own certificate, and `GET /certs` shows it.
fn log_sni(certs: &CertStore) {
    if !certs.is_empty() {
        let store = certs.snapshot();
        let names: Vec<&str> = store.keys().map(String::as_str).collect();
        log::info!(
            "SNI: {} certificate(s) for {}",
            certs.len(),
            names.join(", ")
        );
    }
}

/// The services that are not a listener: the reloader, the optional config watcher, the renewal
/// loop, the control API and the maintenance tick.
fn add_background_services(
    server: &mut Server,
    cfg: &Config,
    applier: Arc<Applier>,
    shared: &mut Shared,
    admin_fd: Option<std::os::unix::io::RawFd>,
) {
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
    let mut admin_acme: Option<Arc<acme::Acme>> = None;
    if let Some(acme) = shared.acme.take() {
        server.add_service(background_service(
            "acme",
            acme::AcmeService::new(Arc::clone(&acme)),
        ));
        admin_acme = Some(acme);
    }
    // Opt-in, because the API writes the configuration file: no `server.admin` section, no port.
    if let Some(admin) = &cfg.server.admin {
        // The management port is not part of the fd handover -- pingora moves its own listener
        // sockets, and this one belongs to axum -- so the process being retired keeps it until its
        // drain ends. The API waits that long plus a margin instead of starting without one.
        // The retiring process can now live as long as its request drain plus its exit drain, so
        // the cap on waiting for the port has to cover both (it is a cap: the bind retries every
        // 100 ms and takes the port the moment it is free).
        let bind_wait = cfg.server.grace_period.unwrap_or(Duration::from_secs(15))
            + cfg.server.shutdown_drain.unwrap_or(Duration::from_secs(2))
            + Duration::from_secs(5);
        server.add_service(background_service(
            "admin",
            AdminService::new(
                admin,
                applier,
                shared.pools.clone(),
                Arc::clone(&shared.certs),
                admin_acme,
                shared.limits.clone(),
                bind_wait,
                admin_fd,
            ),
        ));
    }
    server.add_service(background_service(
        "maintenance",
        Maintenance {
            limits: shared.limits.clone(),
        },
    ));
    // Every normal exit -- SIGTERM, SIGINT, and the old process of an `--upgrade` -- goes
    // through the same shutdown broadcast, so one service driving the `onexit` registry
    // covers the flush-everything-before-we-exit duty for all three.
    server.add_service(background_service(
        "onexit",
        onexit::ExitService::new(cfg.server.shutdown_drain.unwrap_or(Duration::from_secs(2))),
    ));
}

/// Tell the process we are upgrading from that it may hand its listeners over, once our own
/// receiving end can be reached.
///
/// It cannot be done inline: `Server::bootstrap()` blocks until the descriptors arrive, and they only
/// arrive once the old process has been told to send them, so the signal has to come from a second
/// thread. The old process keeps accepting until the handover has actually happened, so nothing is
/// dropped while this thread waits.
///
/// The old process retries its `connect()` five times at one-second intervals, so a receiver that is
/// merely *late* is fine. What is not fine is signalling a receiver that never appears at all: the
/// old process would drain and exit while we cold-bind behind it, and the ports go empty in between.
/// So wait for the socket to be ours (`upgrade_receiver_ready`) and give up on the signal if it never
/// is -- then the old process keeps serving and this start-up fails loudly instead.
fn spawn_upgrade_signal(previous: i32, upgrade_sock: &str, sock_before: Option<u64>) {
    let sock = upgrade_sock.to_string();
    std::thread::spawn(move || {
        if !upgrade_receiver_ready(Path::new(&sock), sock_before, Duration::from_secs(5)) {
            log::error!(
                "--upgrade: no receiving end appeared on {sock} within 5s, so pid {previous} is not \
                 signalled: it keeps the ports and this process will not take them over"
            );
            return;
        }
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

/// Log and stamp every phase pingora moves through, so a handover can be read back from `/status`
/// rather than transcribed from journald. Only started when there is something to take over: in a
/// cold start the phases say nothing the start-up log does not already say.
fn watch_handover_phases(server: &Server) {
    let mut phases = server.watch_execution_phase();
    std::thread::spawn(move || {
        loop {
            match phases.blocking_recv() {
                Ok(phase) => {
                    let name = format!("{phase:?}");
                    log::info!("handover: entering {name}");
                    handover_phase(&name);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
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

/// Periodic upkeep: rate limit buckets no client has touched for ten minutes are forgotten
/// once a minute, so a stream of distinct addresses cannot grow the table without bound.
/// The access-log flush timer lives on the writer thread itself (`server.log_flush`) and the
/// exit drain in `onexit`: pingora stops background services at the *start* of shutdown,
/// while the proxy keeps answering, so anything that owes the last requests a flush cannot
/// be driven from here.
struct Maintenance {
    limits: Arc<Limiters>,
}

#[async_trait]
impl BackgroundService for Maintenance {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let mut sweep = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = sweep.tick() => {
                    let dropped = self.limits.rate.evict_idle(Duration::from_secs(600));
                    let at_cap = self.limits.rate.at_cap();
                    if dropped > 0 || at_cap {
                        // The count alone cannot tell a table full of invented keys from a merely
                        // busy one -- it sticks at the cap -- so say which it is.
                        let cap = if at_cap {
                            format!(
                                ", at the bucket cap of {MAX_BUCKETS} (new keys are evicting cold ones)"
                            )
                        } else {
                            String::new()
                        };
                        log::debug!(
                            "limits: forgot {dropped} idle bucket(s), {} left{cap}",
                            self.limits.rate.len(),
                        );
                    }
                }
            }
        }
    }
}

/// Fail early on what only a real start-up would trip on: a cert/key pair that does not
/// parse, and with `--test` also a port somebody else already holds.
fn preflight(cfg: &Config, bind: bool) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    // The same load for `sites[].tls`, against a store nobody will read: `check` should not call a
    // configuration valid when the certificate it points at does not parse or has expired.
    if let Err(site_errors) = install_site_certs(cfg, &CertStore::empty()) {
        errors.extend(site_errors);
    }
    for l in &cfg.listen {
        if let Some(tls) = &l.tls {
            // The same load the listener does, so `check` reports an unparseable bundle, a key
            // from another certificate, and a certificate that has already expired.
            if let Err(e) = CertPair::from_files(&tls.cert, &tls.key, Origin::Listener) {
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
/// `TlsSettings::with_callbacks` builds an acceptor that carries no certificate at all, and orbweb
/// keeps it that way: the callback installs exactly one pair per handshake, the listener's own pair
/// when the client names nothing. Putting `tls.cert` on the acceptor as well would give openssl two
/// certificates to choose from, and it chooses by the client's signature algorithms -- see the note
/// at the top of [crate::tls].
///
/// The listener's own pair is filed in the store under the names printed on it, so a manually
/// configured certificate answers for its own names even after ACME starts issuing into the same
/// store.
fn tls_listener(
    id: &str,
    tls: &TlsConfig,
    store: Arc<CertStore>,
    alpn: Arc<tlsalpn::Answers>,
) -> Result<TlsSettings, String> {
    let pair = Arc::new(
        CertPair::from_files(&tls.cert, &tls.key, Origin::Listener)
            .map_err(|e| format!("listen {id}: tls: {e}"))?,
    );
    let mut settings = TlsSettings::with_callbacks(Box::new(SniSelector::new(
        id.to_string(),
        Arc::clone(&store),
        Arc::clone(&pair),
        Arc::clone(&alpn),
        tls.client_auth,
    )))
    .map_err(|e| format!("listen {id}: tls settings: {e}"))?;
    if tls.h2 {
        settings.enable_h2();
    }
    // Client certificates, asked for on the handshake rather than on the request: the answer lives
    // on the connection, so one h2 connection carries one identity for all its streams.
    //
    // `client_auth` is the switch and `client_ca` is what it verifies against: a bundle staged next
    // to `client_auth: off` changes nothing on the wire, which is the rollout order (lay the file
    // down first, then turn the mode on).
    //
    // A resumed handshake would not ask again -- that is the bypass nginx's `ssl_verify_client`
    // documentation warns about -- and this listener cannot offer resumption: the ticket count is
    // set to zero below (nothing to hand out on TLS 1.3), and openssl leaves a server's session
    // cache off unless somebody turns it on, so there is no session id to resume either. Verified
    // end to end in `tmp/mtls_check.sh`, which reconnects twice.
    if !tls.client_auth.is_off() {
        let Some(ca) = &tls.client_ca else {
            // `Config::validate` rejects this; the only way here is a `TlsConfig` built in code.
            return Err(format!(
                "listen {id}: `tls.client_auth: {}` needs `tls.client_ca`",
                match tls.client_auth {
                    crate::config::ClientAuth::Required => "required",
                    _ => "optional",
                }
            ));
        };
        apply_client_auth(id, &mut settings, ca, tls.client_auth)?;
    }
    // No session tickets. openssl encrypts them with a key it invents when the `SSL_CTX` is built,
    // and nothing carries that key to the next process, so every ticket issued before an upgrade is
    // unreadable afterwards -- and this openssl does not fall back to a full handshake when it
    // cannot read one: it rejects the ClientHello as a malformed PSK extension
    // (`tls_parse_ctos_psk:bad extension`) and drops the connection, so each visitor's first
    // reconnect after a handover has to fail before it can succeed. Issuing no tickets leaves
    // nothing stale to bring back; the price is one extra round trip per new connection.
    if let Err(e) = settings.set_num_tickets(0) {
        return Err(format!("listen {id}: tls tickets: {e}"));
    }

    // Ours last, so it wins: pingora's selection knows `h2` and `http/1.1` only, and a CA offering
    // `acme-tls/1` alone would be refused before it could show its certificate.
    let picker = AlpnPicker::new(alpn, Arc::clone(&store), Arc::clone(&pair));
    let h2 = tls.h2;
    settings.set_alpn_select_callback(move |ssl, offered| picker.select(ssl, offered, h2));
    for name in &pair.names {
        if store.lookup(name).is_some() {
            log::debug!("listen {id}: {name} already has a certificate, keeping the first one");
            continue;
        }
        store.insert(name, Arc::clone(&pair));
    }
    Ok(settings)
}

/// 继承来的 fd 分完的结果:一条「不能继续」的理由,以及认领到的管理口那一发。
#[derive(Default)]
struct Seeded {
    fatal: Option<String>,
    admin_fd: Option<std::os::unix::io::RawFd>,
}

/// Register the listening descriptors the supervisor opened on our behalf.
///
/// Returns a fatal message when the two ways of getting a socket overlap: `--upgrade` receives
/// descriptors from a *predecessor process*, which contradicts a supervisor that already holds
/// them -- binding would fail with `EADDRINUSE` against the supervisor's own socket, so the
/// combination has to be refused rather than guessed at.
///
/// Besides pingora's listeners, the management socket is claimed here too: it is not a `listen[]`
/// entry, so nobody else would take it, and leaving it in the supervisor's hands while we bind our
/// own is the same `EADDRINUSE` in a different place.
fn seed_inherited_listeners(server: &mut Server, cfg: &Config, upgrade: bool) -> Seeded {
    let inherited = socket_activation::collect();
    if inherited.is_empty() {
        return Seeded::default();
    }
    if upgrade {
        return Seeded {
            fatal: Some(
                "--upgrade receives listening sockets from the process being replaced, but the \
                 supervisor already passed this process its own: restart the service instead \
                 (with a socket unit the ports do not close during a restart)."
                    .to_string(),
            ),
            ..Default::default()
        };
    }
    // Reusing an inherited descriptor is pingora's `--upgrade` machinery (`from_raw_fd` + a
    // second `listen()` on a socket that is already listening), and that machinery is supported
    // on Linux only -- the same reason `--upgrade` is refused elsewhere in this file. Off Linux
    // the descriptor is accepted by the kernel but never yields an accept, so refusing beats
    // starting a server that quietly never answers.
    if !cfg!(target_os = "linux") {
        return Seeded {
            fatal: Some(format!(
                "{} listening socket(s) were inherited from the supervisor, which pingora can \
                 reuse on Linux only",
                inherited.len()
            )),
            ..Default::default()
        };
    }
    let addrs: Vec<String> = cfg.listen.iter().map(|l| l.addr.clone()).collect();
    let matched = socket_activation::match_addrs(&inherited, &addrs);
    for (addr, fd) in &matched.used {
        server.add_inherited_listen_fd(addr, *fd);
    }
    if !matched.used.is_empty() {
        let taken: Vec<String> = matched
            .used
            .iter()
            .map(|(addr, fd)| format!("{addr} (fd {fd})"))
            .collect();
        log::info!(
            "socket activation: listening on {} socket(s) held by the supervisor: {}",
            matched.used.len(),
            taken.join(", ")
        );
    }
    // The management listener is not a `listen[]` entry, so pingora never asks for it -- and while
    // the socket unit holds that port, binding it ourselves would fail with `EADDRINUSE` against
    // the socket that was just handed over. Claim it by address and hand the descriptor to
    // `AdminService`, which serves on it instead of binding.
    let mut extra = matched.extra;
    let mut admin_fd = None;
    if let Some(admin) = &cfg.server.admin {
        if let Some(sock) = socket_activation::claim(&mut extra, &admin.listen) {
            log::info!(
                "socket activation: the admin api takes socket {} ({}), held by the supervisor",
                sock.name.as_deref().unwrap_or("unnamed"),
                sock.addr
            );
            admin_fd = Some(sock.fd);
        }
    }
    // An inherited socket nobody claimed must be closed here: it keeps the port occupied, so the
    // next start could not bind it, and pingora never sees it (it only prunes what is registered).
    for extra in &extra {
        let name = extra.name.as_deref().unwrap_or("unnamed");
        log::warn!(
            "socket activation: closing inherited socket {name} ({}), which no listen[] entry or \
             server.admin.listen claims",
            extra.addr
        );
        unsafe { libc::close(extra.fd) };
    }
    for addr in &matched.missing {
        log::warn!(
            "socket activation: no inherited socket for {addr}; binding it ourselves \
             (add a matching ListenStream= to the socket unit, or stop it first)"
        );
    }
    Seeded {
        fatal: None,
        admin_fd,
    }
}

fn fail(errors: Vec<String>) -> ExitCode {
    for e in &errors {
        eprintln!("orbweb: {e}");
    }
    ExitCode::FAILURE
}

#[cfg(test)]
mod shutdown_budget_tests {
    use super::whole_seconds;
    use std::time::Duration;

    /// 亚秒的停机预算不许变成「不等」:pingora 收的单位是整秒,截断会把 `500ms` 写成 `0`,而 `0`
    /// 在它那里是「跳过等待」—— 跟运维明确写 `0` 是同一个值。于是「等半秒」这个设置把自己关掉了。
    #[test]
    fn a_sub_second_shutdown_budget_still_waits() {
        assert_eq!(whole_seconds(Duration::ZERO), 0, "0 仍是「不等」的唯一写法");
        assert_eq!(whole_seconds(Duration::from_millis(500)), 1);
        assert_eq!(
            whole_seconds(Duration::from_millis(5_000)),
            5,
            "整秒不许被拉长"
        );
        assert_eq!(whole_seconds(Duration::from_millis(5_001)), 6);
    }
}

#[cfg(test)]
mod upgrade_launch_tests {
    use super::*;

    #[test]
    fn cold_upgrade_and_test_upgrade_keep_the_original_launch_behavior() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("orbweb-launch-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let yaml = format!(
            "server:\n  mime_types: ''\n  pid_file: {}/orbweb.pid\n  upgrade_sock: {}/orbweb.sock\nlisten:\n  - id: web\n    addr: 127.0.0.1:0\nsites:\n  - name: site\n    listen: [web]\n    server_names: [example.test]\n    locations:\n      - path: /\n        return: 200\n",
            dir.display(),
            dir.display()
        );
        let cfg =
            Config::load_with(Path::new("upgrade-launch.yaml"), &|_| Ok(yaml.clone())).unwrap();
        let cold = plan_launch(&cfg, false, true, false).unwrap();
        assert!(!cold.opt.upgrade, "a cold start binds fresh");
        assert!(cold.previous.is_none());
        drop(cold);
        let test = plan_launch(&cfg, false, true, true).unwrap();
        assert!(test.opt.test);
        assert!(
            !test.opt.upgrade,
            "test mode must not signal a running process"
        );
        assert!(test.handover_lock.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod tls_listener_tests {
    use super::*;

    /// A listener's cert, key, and a bundle it could accept client certificates from -- whatever
    /// `tls_listener` needs to be handed so it can be built at all.
    fn pem_dir(tag: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("orbweb-{}-{}-{nonce}", tag, std::process::id()));
        std::fs::create_dir_all(&dir).expect("the probe directory");
        let key = rcgen::KeyPair::generate().expect("a key");
        let params = rcgen::CertificateParams::new(vec![format!("{tag}.test")]).expect("params");
        let cert = params.self_signed(&key).expect("a self-signed certificate");
        std::fs::write(dir.join("cert.pem"), cert.pem()).expect("the certificate");
        std::fs::write(dir.join("key.pem"), key.serialize_pem()).expect("the key");
        // A self-signed certificate stands in for a client CA here: these tests read the policy off
        // the acceptor, they do not complete a handshake with it.
        let ca_key = rcgen::KeyPair::generate().expect("a ca key");
        let ca_params =
            rcgen::CertificateParams::new(vec!["client-ca.test".to_string()]).expect("ca params");
        let ca = ca_params
            .self_signed(&ca_key)
            .expect("a self-signed ca certificate");
        std::fs::write(dir.join("client-ca.pem"), ca.pem()).expect("the ca certificate");
        dir
    }

    fn settings_for(dir: &std::path::Path, auth: crate::config::ClientAuth) -> TlsSettings {
        tls_listener(
            "web",
            &TlsConfig {
                cert: dir.join("cert.pem"),
                key: dir.join("key.pem"),
                h2: true,
                client_ca: Some(dir.join("client-ca.pem")),
                client_auth: auth,
            },
            Arc::new(CertStore::empty()),
            Arc::new(tlsalpn::Answers::default()),
        )
        .expect("the listener's TLS settings")
    }

    /// The knob above has to survive every refactor of this function: a rebuilt `TlsSettings` that
    /// forgets it hands out tickets again, and the failure it prevents is invisible in the access
    /// log (the request never exists) -- it only shows up as a visitor needing three tries at the
    /// login form after a deploy.
    #[test]
    fn a_tls_listener_issues_no_session_tickets() {
        let dir = pem_dir("tickets");
        let settings = tls_listener(
            "web",
            &TlsConfig {
                cert: dir.join("cert.pem"),
                key: dir.join("key.pem"),
                h2: true,
                ..Default::default()
            },
            Arc::new(CertStore::empty()),
            Arc::new(tlsalpn::Answers::default()),
        )
        .expect("the listener's TLS settings");

        // The getter sits on `SslContextRef`, which `TlsSettings` does not deref to, so the count is
        // read off the context itself.
        let left = unsafe { openssl_sys::SSL_CTX_get_num_tickets(settings.as_ptr()) };
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            left, 0,
            "tickets off means the context offers none, got {left}"
        );
    }

    /// The three modes are two openssl bits, and those bits are the feature: `optional` asks and
    /// forgives, `required` asks and insists. They are read off the context because the way this
    /// breaks in a refactor is a listener that quietly stops demanding certificates -- every request
    /// still answers 200, and the only witness is a handshake log nobody reads.
    #[test]
    fn the_client_certificate_modes_land_on_the_verify_bits() {
        use crate::config::ClientAuth;
        let dir = pem_dir("clientauth");
        let mode = |auth| {
            let settings = settings_for(&dir, auth);
            // `SSL_CTX_get_verify_mode` answers with the raw bits, which is what openssl will act on.
            let bits = unsafe { openssl_sys::SSL_CTX_get_verify_mode(settings.as_ptr()) };
            drop(settings);
            bits
        };
        let peer = openssl_sys::SSL_VERIFY_PEER;
        let must = openssl_sys::SSL_VERIFY_FAIL_IF_NO_PEER_CERT;

        let off = mode(ClientAuth::Off);
        assert_eq!(
            off & peer,
            0,
            "`off` must not send a CertificateRequest at all, got {off:#x}"
        );

        let optional = mode(ClientAuth::Optional);
        assert_ne!(
            optional & peer,
            0,
            "`optional` must ask, which is SSL_VERIFY_PEER"
        );
        assert_eq!(
            optional & must,
            0,
            "`optional` must forgive a client that sends nothing"
        );

        let required = mode(ClientAuth::Required);
        assert_ne!(required & peer, 0, "`required` must ask");
        assert_ne!(
            required & must,
            0,
            "`required` must end the handshake when nothing arrives"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bundle that is not a bundle has to be a start-up error with the file's name in it, not a
    /// handshake that fails for every client -- the second shape is a down endpoint nobody can
    /// explain from the access log, because no request ever reaches it.
    #[test]
    fn a_client_ca_the_acceptor_cannot_read_is_an_error_about_that_file() {
        use crate::config::ClientAuth;
        let dir = pem_dir("badca");
        std::fs::write(dir.join("client-ca.pem"), "not a certificate\n").expect("the junk file");
        let errors = match tls_listener(
            "web",
            &TlsConfig {
                cert: dir.join("cert.pem"),
                key: dir.join("key.pem"),
                h2: true,
                client_ca: Some(dir.join("client-ca.pem")),
                client_auth: ClientAuth::Required,
            },
            Arc::new(CertStore::empty()),
            Arc::new(tlsalpn::Answers::default()),
        ) {
            Ok(_) => panic!("junk in tls.client_ca must not build a listener"),
            Err(e) => e,
        };
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            errors.contains("client-ca.pem") && errors.contains("client_ca"),
            "the error has to name the file and the key: {errors}"
        );
    }
}

#[cfg(test)]
mod transport_timeout_tests {
    use std::time::Duration;

    use pingora::http::ResponseHeader;
    use pingora::prelude::ErrorType;
    use pingora::protocols::http::v1::server::HttpSession;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::time::{sleep, timeout};

    #[tokio::test]
    async fn slow_header_is_closed_even_when_bytes_keep_arriving() {
        let (mut client, server) = duplex(1024);
        let mut session = HttpSession::new(Box::new(server));
        session.set_request_header_timeouts(
            Some(Duration::from_millis(120)),
            Some(Duration::from_secs(1)),
            false,
        );
        let task = tokio::spawn(async move { session.read_request().await });
        client.write_all(b"GET / HTTP/1.1\r\nHost: ").await.unwrap();
        for _ in 0..5 {
            sleep(Duration::from_millis(30)).await;
            if client.write_all(b"x").await.is_err() {
                break;
            }
        }
        let error = timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(matches!(error.etype, ErrorType::ReadTimedout));
        let mut byte = [0; 1];
        assert_eq!(client.read(&mut byte).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn reused_connection_closes_after_idle_timeout() {
        let (mut client, server) = duplex(1024);
        let mut session = HttpSession::new(Box::new(server));
        session.set_request_header_timeouts(
            Some(Duration::from_secs(1)),
            Some(Duration::from_millis(60)),
            true,
        );
        let task = tokio::spawn(async move { session.read_request().await });
        assert!(
            timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_none()
        );
        let mut byte = [0; 1];
        assert_eq!(client.read(&mut byte).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn upload_may_outlive_timeout_when_each_part_makes_progress() {
        let (mut client, server) = duplex(1024);
        let mut session = HttpSession::new(Box::new(server));
        session.set_read_timeout(Some(Duration::from_millis(250)));
        let task = tokio::spawn(async move {
            session.read_request().await.unwrap();
            let mut body = Vec::new();
            while let Some(bytes) = session.read_body_bytes().await.unwrap() {
                body.extend_from_slice(&bytes);
            }
            body
        });
        client
            .write_all(b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 4\r\n\r\n")
            .await
            .unwrap();
        for byte in b"data" {
            sleep(Duration::from_millis(90)).await;
            client.write_all(&[*byte]).await.unwrap();
        }
        assert_eq!(
            timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap(),
            b"data"
        );
    }

    #[tokio::test]
    async fn upload_timeout_excludes_time_when_application_stops_reading() {
        let (mut client, server) = duplex(1024);
        let mut session = HttpSession::new(Box::new(server));
        session.set_read_timeout(Some(Duration::from_millis(100)));
        client
            .write_all(b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 1\r\n\r\n")
            .await
            .unwrap();
        session.read_request().await.unwrap();
        // Cancel a pending read as the proxy's select loop does, then model a
        // longer pause while it is applying backpressure to the upstream.
        assert!(
            timeout(Duration::from_millis(20), session.read_body_bytes())
                .await
                .is_err()
        );
        sleep(Duration::from_millis(150)).await;
        client.write_all(b"x").await.unwrap();
        let body = timeout(Duration::from_secs(1), session.read_body_bytes())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(&body[..], b"x");
    }

    #[tokio::test]
    async fn stalled_upload_and_blocked_response_release_the_connection() {
        let (mut client, server) = duplex(1024);
        let mut session = HttpSession::new(Box::new(server));
        session.set_read_timeout(Some(Duration::from_millis(60)));
        let task = tokio::spawn(async move {
            session.read_request().await.unwrap();
            session.read_body_bytes().await
        });
        client
            .write_all(b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 1\r\n\r\n")
            .await
            .unwrap();
        let error = timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(matches!(error.etype, ErrorType::ReadTimedout));
        let mut byte = [0; 1];
        assert_eq!(client.read(&mut byte).await.unwrap(), 0);

        let (mut client, server) = duplex(64);
        let mut session = HttpSession::new(Box::new(server));
        session.set_write_timeout(Some(Duration::from_millis(60)));
        let task = tokio::spawn(async move {
            session.read_request().await.unwrap();
            let mut header = ResponseHeader::build(200, None).unwrap();
            header.insert_header("x-large", "x".repeat(1024)).unwrap();
            session.write_response_header(Box::new(header)).await
        });
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        let error = timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(matches!(error.etype, ErrorType::WriteTimedout));
        let mut output = Vec::new();
        client.read_to_end(&mut output).await.unwrap();
        assert!(output.starts_with(b"HTTP/1.1 200"));
    }

    #[tokio::test]
    async fn slow_download_can_progress_longer_than_write_timeout() {
        let (mut client, server) = duplex(32);
        let mut session = HttpSession::new(Box::new(server));
        session.set_write_timeout(Some(Duration::from_millis(180)));
        let task = tokio::spawn(async move {
            session.read_request().await.unwrap();
            let mut header = ResponseHeader::build(200, None).unwrap();
            header.insert_header("content-length", "256").unwrap();
            session
                .write_response_header(Box::new(header))
                .await
                .unwrap();
            session.write_body(&[b'x'; 256]).await.unwrap();
            session.finish_body().await.unwrap();
        });
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        let mut output = Vec::new();
        let mut buf = [0; 16];
        loop {
            let n = timeout(Duration::from_secs(2), client.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                break;
            }
            output.extend_from_slice(&buf[..n]);
            sleep(Duration::from_millis(30)).await;
        }
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        let split = output.windows(4).position(|s| s == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(&output[split..], &[b'x'; 256]);
    }

    #[tokio::test]
    async fn h2_stalled_upload_does_not_cancel_a_sibling_stream() {
        use pingora::protocols::Digest;
        use pingora::protocols::http::v2::server::{self, H2Accept};
        use tokio::sync::oneshot;

        let (client_io, server_io) = duplex(65536);
        let (result_tx, result_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let mut connection = server::handshake(Box::new(server_io), None).await.unwrap();
            let mut result_tx = Some(result_tx);
            while let Some(event) = server::HttpSession::from_h2_conn(
                &mut connection,
                std::sync::Arc::new(Digest::default()),
            )
            .await
            .unwrap()
            {
                if let H2Accept::Session(mut session) = event {
                    if session.req_header().uri.path() == "/slow" {
                        let result_tx = result_tx.take().unwrap();
                        tokio::spawn(async move {
                            session.set_read_timeout(Some(Duration::from_millis(100)));
                            let error = session.read_body_bytes().await.unwrap_err();
                            let _ = result_tx.send(matches!(error.etype, ErrorType::ReadTimedout));
                        });
                    } else {
                        session
                            .write_response_header(
                                Box::new(ResponseHeader::build(200, None).unwrap()),
                                true,
                            )
                            .unwrap();
                    }
                }
            }
        });
        let (client, connection) = h2::client::handshake(client_io).await.unwrap();
        let client_driver = tokio::spawn(connection);
        let mut client = client.ready().await.unwrap();
        let slow = http::Request::builder()
            .method("POST")
            .uri("https://a/slow")
            .body(())
            .unwrap();
        let (_slow_response, _slow_body) = client.send_request(slow, false).unwrap();
        let mut client = client.ready().await.unwrap();
        let fast = http::Request::builder()
            .uri("https://a/fast")
            .body(())
            .unwrap();
        let (fast_response, _) = client.send_request(fast, true).unwrap();
        let response = timeout(Duration::from_secs(1), fast_response)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        assert!(
            timeout(Duration::from_secs(1), result_rx)
                .await
                .unwrap()
                .unwrap()
        );
        drop(client);
        client_driver.abort();
        server.abort();
    }

    #[tokio::test]
    async fn h2_download_progress_resets_flow_control_timeout() {
        use pingora::protocols::Digest;
        use pingora::protocols::http::v2::server::{self, H2Accept};
        use tokio::sync::oneshot;

        let (client_io, server_io) = duplex(65536);
        let (done_tx, done_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let mut connection = server::handshake(Box::new(server_io), None).await.unwrap();
            let mut done_tx = Some(done_tx);
            while let Some(event) = server::HttpSession::from_h2_conn(
                &mut connection,
                std::sync::Arc::new(Digest::default()),
            )
            .await
            .unwrap()
            {
                if let H2Accept::Session(mut session) = event {
                    let done_tx = done_tx.take().unwrap();
                    tokio::spawn(async move {
                        session.set_write_timeout(Some(Duration::from_millis(400)));
                        session
                            .write_response_header(
                                Box::new(ResponseHeader::build(200, None).unwrap()),
                                false,
                            )
                            .unwrap();
                        let result = session
                            .write_body(bytes::Bytes::from(vec![b'x'; 320 * 1024]), true)
                            .await;
                        let _ = done_tx.send(result.is_ok());
                    });
                }
            }
        });
        let (client, connection) = h2::client::handshake(client_io).await.unwrap();
        let client_driver = tokio::spawn(connection);
        let mut client = client.ready().await.unwrap();
        let request = http::Request::builder()
            .uri("https://a/download")
            .body(())
            .unwrap();
        let (response, _) = client.send_request(request, true).unwrap();
        let mut body = timeout(Duration::from_secs(2), response)
            .await
            .unwrap()
            .unwrap()
            .into_body();
        let mut received = 0;
        while let Some(chunk) = timeout(Duration::from_secs(2), body.data()).await.unwrap() {
            let chunk = chunk.unwrap();
            assert!(chunk.iter().all(|byte| *byte == b'x'));
            received += chunk.len();
            body.flow_control().release_capacity(chunk.len()).unwrap();
            sleep(Duration::from_millis(60)).await;
        }
        assert_eq!(received, 320 * 1024);
        assert!(
            timeout(Duration::from_secs(2), done_rx)
                .await
                .unwrap()
                .unwrap()
        );
        drop(client);
        client_driver.abort();
        server.abort();
    }

    #[tokio::test]
    async fn websocket_can_remain_idle_past_request_body_timeout() {
        let (mut client, server) = duplex(1024);
        let mut session = HttpSession::new(Box::new(server));
        session.set_read_timeout(Some(Duration::from_millis(60)));
        let task = tokio::spawn(async move {
            session.read_request().await.unwrap();
            let mut header = ResponseHeader::build(101, None).unwrap();
            header.set_version(http::Version::HTTP_11);
            session
                .write_response_header(Box::new(header))
                .await
                .unwrap();
            session.read_body_bytes().await.unwrap().unwrap()
        });
        client
            .write_all(
                b"GET / HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = [0; 128];
        let n = client.read(&mut response).await.unwrap();
        assert!(response[..n].starts_with(b"HTTP/1.1 101"));
        sleep(Duration::from_millis(150)).await;
        client.write_all(b"hello").await.unwrap();
        assert_eq!(
            &timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()[..],
            b"hello"
        );
    }
}

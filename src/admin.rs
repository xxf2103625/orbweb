//! The control API: read what is running, change it, see which backends are healthy.
//!
//! Off unless `server.admin` is configured, because every endpoint can change the running
//! configuration. It runs as its own pingora background service on its own port, so a stuck or
//! slow management client never occupies a proxy worker.
//!
//! The configuration itself is the source of truth: `PUT /config` takes a whole entry file,
//! validates it exactly like `orbweb check` does, writes it to disk and then applies it through
//! the same [`Applier`] `SIGHUP` uses. `ETag`/`If-Match` keeps a Web UI from overwriting an edit
//! someone else made to the file in the meantime.

use std::net::SocketAddr;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use ipnet::IpNet;
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;
use serde::Deserialize;
use serde_json::json;
use serde_yaml_ng::Value as Yaml;
use std::convert::Infallible;
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::broadcast;
use tokio_stream::wrappers::ReceiverStream;

use crate::acme::Acme;
use crate::config::{AdminConfig, AdminRole, Config, ServerEntry};
use crate::edit;
use crate::limits::Limiters;
use crate::live;
use crate::metrics;
use crate::pool::Pools;
use crate::reload::{Applier, EditError, Reject, Source};
use crate::session::Sessions;
use crate::tls::CertStore;

/// Who changed the configuration, from `X-Orbweb-Actor`; the audit log is near useless without it.
const ACTOR_HEADER: &str = "x-orbweb-actor";

/// The cookie `POST /login` sets: `HttpOnly`, so a script that got injected into the page cannot
/// read out the value that *is* the credential.
const SESSION_COOKIE: &str = "orbweb_session";
/// Its companion, deliberately readable: every mutation has to send this value back in a header,
/// which a request a third-party page managed to make cannot do.
const CSRF_COOKIE: &str = "orbweb_csrf";
const CSRF_HEADER: &str = "x-csrf-token";

/// What `server.admin.allow` means when it is not written: the API answers to this machine only.
/// A management port bound to `0.0.0.0` with nothing said about who may connect is a port on every
/// interface the box has.
const DEFAULT_ALLOW: [&str; 2] = ["127.0.0.0/8", "::1/128"];

/// One configured credential.
struct Credential {
    token: String,
    role: AdminRole,
    /// The audit-log name when the caller brings no `X-Orbweb-Actor`.
    name: String,
}

struct AdminState {
    applier: Arc<Applier>,
    pools: Arc<Pools>,
    certs: Arc<CertStore>,
    /// Issuance state, `None` when `server.auto_tls` is off. `GET /certs` reports what is *missing*
    /// from here: a site whose order keeps failing has no certificate to list at all.
    acme: Option<Arc<Acme>>,
    /// The limiter tables, so a scrape can report how many keys they are tracking.
    limits: Arc<Limiters>,
    /// Who may talk to this API at all. Empty means the API is unauthenticated: every request is
    /// then an anonymous `admin`, which is what a configuration with no `token` asks for.
    creds: Vec<Credential>,
    /// Source addresses the API answers to. Empty when the listener has no address to check
    /// (a unix socket), or when `allow` was written empty, which refuses everything.
    allow: Vec<IpNet>,
    /// `server.admin.real_ip_from`: proxies whose `X-Forwarded-For` may name the client. Only the
    /// login throttle and the log line follow it; `allow` above is the gate, and it reads the peer.
    trusted: Vec<IpNet>,
    /// True when the listener is a unix socket: there is no peer address, so `allow` is not
    /// consulted and the socket's own mode is the access control.
    socket: bool,
    /// `server.admin.ui`: serve the embedded page under `/ui/`.
    ui: bool,
    /// Browser sessions issued by `POST /login`, and the login-attempt counters behind it. Both live
    /// in this process: a restart logs every browser out, which is cheaper than a signing key that
    /// itself needs a file, a mode, and a rotation plan.
    sessions: Arc<Sessions>,
    started: Instant,
}

/// The service pingora supervises.
pub struct AdminService {
    listen: String,
    state: Arc<AdminState>,
    /// How long [`bind_waiting`] may wait for `listen` to come free -- the drain window of the
    /// process a binary upgrade is retiring, plus a margin.
    bind_wait: Duration,
}

impl AdminService {
    pub fn new(
        cfg: &AdminConfig,
        applier: Arc<Applier>,
        pools: Arc<Pools>,
        certs: Arc<CertStore>,
        acme: Option<Arc<Acme>>,
        limits: Arc<Limiters>,
        bind_wait: Duration,
    ) -> Self {
        let mut creds: Vec<Credential> = cfg
            .tokens
            .iter()
            .enumerate()
            .map(|(i, entry)| Credential {
                // An unnamed entry still has to be attributable in the audit log, and the position
                // in the list is the one thing about it that is not a secret.
                name: entry
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("tokens#{}", i + 1)),
                role: entry.role,
                token: entry.token.clone(),
            })
            .collect();
        if let Some(token) = &cfg.token {
            creds.push(Credential {
                token: token.clone(),
                role: AdminRole::Admin,
                name: "token".into(),
            });
        }
        // `check` has already rejected anything that does not parse, so a failure here is a
        // configuration that arrived by some other route: keep the networks that did parse.
        let entries: Vec<&str> = match &cfg.allow {
            Some(list) => list.iter().map(String::as_str).collect(),
            None => DEFAULT_ALLOW.to_vec(),
        };
        let allow = entries
            .iter()
            .filter_map(|entry| crate::access::parse_networks(entry))
            .flatten()
            .collect();
        let trusted = cfg
            .real_ip_from
            .iter()
            .filter_map(|entry| crate::access::parse_networks(entry))
            .flatten()
            .collect();
        AdminService {
            listen: cfg.listen.clone(),
            bind_wait,
            state: Arc::new(AdminState {
                applier,
                pools,
                certs,
                acme,
                limits,
                creds,
                allow,
                trusted,
                socket: cfg.listen.starts_with("unix:"),
                ui: cfg.ui,
                sessions: Arc::new(Sessions::default()),
                started: Instant::now(),
            }),
        }
    }

    /// The credentials half of the start-up line: how many secrets answer, and whether any of them
    /// is read-only, because a scrape that cannot write is a thing operators forget they set up.
    fn creds_note(&self) -> String {
        let creds = &self.state.creds;
        match creds.len() {
            0 => "no credentials configured".into(),
            1 => format!("bearer token required, role {}", creds[0].role.name()),
            len => format!(
                "{len} bearer tokens, {} of them read-only",
                creds.iter().filter(|c| c.role == AdminRole::Viewer).count()
            ),
        }
    }

    /// The page half of the start-up line. `ui: true` in a binary built without assets is a switch
    /// pointing at nothing, and the operator finds that out fastest when the line says so.
    fn page_note(&self) -> String {
        if !self.state.ui {
            "page off (server.admin.ui: false)".into()
        } else if crate::ui::EMBEDDED {
            "page at /ui/".into()
        } else {
            "ui is on but this binary carries no page".into()
        }
    }

    /// The other half: which source addresses get an answer at all.
    fn allow_note(&self) -> String {
        if self.state.socket {
            "source addresses do not apply to a socket".into()
        } else if self.state.allow.is_empty() {
            "no source address is allowed".into()
        } else {
            self.state
                .allow
                .iter()
                .map(|net| net.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    }
}

#[async_trait]
impl BackgroundService for AdminService {
    async fn start(&self, shutdown: ShutdownWatch) {
        match self.listen.strip_prefix("unix:") {
            Some(path) => self.serve_socket(PathBuf::from(path), shutdown).await,
            None => self.serve_tcp(shutdown).await,
        }
    }
}

impl AdminService {
    async fn serve_tcp(&self, mut shutdown: ShutdownWatch) {
        let Some(listener) = bind_waiting(&self.listen, self.bind_wait, &mut shutdown).await else {
            // Logged by `bind_waiting`. A proxy that works beats an API that arrived late.
            return;
        };
        log::info!(
            "admin api on http://{} ({}; sources: {}; {})",
            self.listen,
            self.creds_note(),
            self.allow_note(),
            self.page_note()
        );
        let app = router(self.state.clone()).into_make_service_with_connect_info::<SocketAddr>();
        if let Err(e) = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown.changed().await;
            })
            .await
        {
            log::error!("admin api: {e}");
        }
    }

    async fn serve_socket(&self, path: PathBuf, mut shutdown: ShutdownWatch) {
        // A live process owns the name: taking it would leave that one serving on an unlinked
        // inode while this one answers on the path, which is two processes and one socket file.
        if std::os::unix::net::UnixStream::connect(&path).is_ok() {
            log::error!(
                "admin: something is already listening on {}; stop it first",
                path.display()
            );
            return;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => {
                // Nothing answered the probe, so this is a file a crashed process left behind:
                // removing it is what makes the next start-up work without someone logging in.
                log::warn!("admin: removing the stale socket file {}", path.display());
                if let Err(e) = std::fs::remove_file(&path) {
                    log::error!("admin: cannot remove {}: {e}", path.display());
                    return;
                }
            }
            Ok(_) => {
                log::error!("admin: {} exists and is not a socket", path.display());
                return;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                log::error!("admin: cannot inspect {}: {e}", path.display());
                return;
            }
        }
        let listener = match UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(e) => {
                log::error!("admin: cannot bind unix:{}: {e}", path.display());
                return;
            }
        };
        // This API rewrites the configuration, so the socket is not another user's to talk to:
        // the file mode is the access control a unix listener has.
        if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            log::warn!("admin: cannot set permissions on {}: {e}", path.display());
        }
        log::info!(
            "admin api on unix:{} (0600; {})",
            path.display(),
            self.creds_note()
        );
        let app = router(self.state.clone());
        if let Err(e) = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown.changed().await;
            })
            .await
        {
            log::error!("admin api: {e}");
        }
    }
}

fn router(state: Arc<AdminState>) -> Router {
    let api = Router::new()
        .route("/status", get(status))
        .route("/config", get(get_config).put(put_config))
        .route("/config/history", get(history))
        .route("/config/rollback", post(rollback))
        .route("/check", post(check))
        .route("/reload", post(reload))
        .route("/sites", get(list_sites))
        .route("/sites/{name}", get(get_site).put(put_site))
        .route("/sites/{name}/enabled", put(put_site_enabled))
        .route("/check/site", post(check_site))
        .route("/whoami", get(whoami))
        .route("/upstreams/{name}/servers", put(put_servers))
        .route("/cache/purge", post(purge_cache))
        .route("/certs", get(list_certs))
        .route("/certs/issue", post(issue_cert))
        .route("/log/level", get(get_log_level).put(put_log_level))
        // Both read the lines the process still holds in memory; `/logs/stream` keeps sending them
        // as they are written. A read, so a `viewer` token can watch a deploy.
        .route("/logs", get(logs))
        .route("/logs/stream", get(logs_stream))
        // A scrape is a monitor too, but one that reads which sites and backends exist, so it is
        // not open the way `/healthz` is: metrics should not face the public internet.
        .route("/metrics", get(scrape))
        // Ending a session is a read of nothing and a write to the table, and it has to be reachable
        // with the session it is ending, so it lives inside the authenticated group.
        .route("/logout", post(logout))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authenticate,
        ));
    // `/login` is the one endpoint that answers before there is a credential to check -- it is how
    // you get one. It is still behind the address list, and behind the attempt counter inside it.
    let login = Router::new().route("/login", post(login));
    // The page and its bundle are outside the API's authentication on purpose: an HTML shell and a
    // script carry no configuration, and the token is asked for by the page's first `fetch`, not by
    // the file that asks for it. `ui: false` leaves the routes unregistered, so the box answers 404
    // for `/ui/` and the API is all there is.
    let page = if state.ui {
        Router::new()
            .route("/ui", get(ui_shell))
            .route("/ui/", get(ui_shell))
            .route("/ui/{*path}", get(ui_asset))
    } else {
        Router::new()
    };
    // The address list goes over both of those and nothing else: `/healthz` and `/readyz` stay
    // open so a monitor needs neither a token nor a place in `allow`, and the page carries no
    // configuration to protect.
    let gated = api
        .merge(login)
        .layer(axum::middleware::from_fn_with_state(state.clone(), gate));
    Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/readyz", get(readyz))
        .merge(gated)
        .merge(page)
        .with_state(state)
        // Outside everything else, so an unmatched path's 404 carries it too: which program is
        // answering is the one thing a caller should never have to guess per endpoint.
        .layer(axum::middleware::from_fn(stamp_server))
}

/// `Server: orbweb` on every answer from the management port, as on every answer from the proxy.
async fn stamp_server(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    response
        .headers_mut()
        .insert(header::SERVER, HeaderValue::from_static("orbweb"));
    response
}

/// Everything the page is served with. `unsafe-inline` for styles is vite's doing — it inlines the
/// critical CSS into `index.html` — while scripts stay `'self'`, which is the part that matters:
/// nothing can add a script to this origin without the token anyway, but a page that can be
/// injected into is a page that can be made to send the token somewhere.
fn asset_headers(asset: &crate::ui::Asset) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&asset.content_type)
            .unwrap_or(HeaderValue::from_static("text/plain")),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if asset.immutable {
            "public, max-age=31536000, immutable"
        } else {
            "no-store"
        }),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data:; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers
}

fn serve_ui(path: &str) -> Response {
    match crate::ui::lookup(path) {
        Some(asset) => (StatusCode::OK, asset_headers(&asset), asset.bytes).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            crate::ui::MISSING,
        )
            .into_response(),
    }
}

async fn ui_shell() -> Response {
    serve_ui("")
}

async fn ui_asset(Path(path): Path<String>) -> Response {
    serve_ui(&path)
}

/// `GET /metrics`: the Prometheus text exposition, rendered now rather than cached.
async fn scrape(State(state): State<Arc<AdminState>>) -> Response {
    let snapshot = metrics::Snapshot {
        pools: &state.pools,
        certs: &state.certs,
        config_version: state.applier.version(),
        last_apply_ok: state.applier.last_apply_ok(),
        rate_keys: state.limits.rate.len(),
    };
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        metrics::render(&snapshot),
    )
        .into_response()
}

/// `GET /readyz`: can this instance serve traffic? Deliberately not the same question as
/// `/healthz`: an orchestrator should stop sending requests to an instance whose backends are all
/// dead, and should not restart it -- a new process would find the same dead backends, and killing
/// the ones that are still answering would only spread the outage.
async fn readyz(State(state): State<Arc<AdminState>>) -> Response {
    let tables = state.applier.tables();
    if tables.is_empty() || tables.iter().all(|table| table.site_count() == 0) {
        return (StatusCode::SERVICE_UNAVAILABLE, "no site is serving\n").into_response();
    }
    let pools = state.pools.status();
    let mut dead: Vec<String> = Vec::new();
    for table in tables {
        let guard = table.load();
        for site in guard.sites() {
            for location in &site.locations {
                let name: &str = match &location.upstream {
                    Some(name) => name,
                    None => continue,
                };
                if let Some(upstream) = pools.iter().find(|u| u.name == name)
                    && !upstream
                        .backends
                        .iter()
                        .any(|b| b.healthy && !b.marked_down)
                    && !dead.iter().any(|held| held == name)
                {
                    dead.push(name.to_string());
                }
            }
        }
    }
    if dead.is_empty() {
        return (StatusCode::OK, "ready\n").into_response();
    }
    (
        StatusCode::SERVICE_UNAVAILABLE,
        format!("no healthy backend behind: {}\n", dead.join(", ")),
    )
        .into_response()
}

/// What `/logs` and `/logs/stream` are asked for.
#[derive(Debug, Deserialize)]
struct LogQuery {
    /// `access`, `error`, or `both`. `access` when nothing is said.
    #[serde(default)]
    kind: Option<String>,
    /// How many lines to start from, **per kind**. The ring's capacity is the ceiling.
    #[serde(default)]
    tail: Option<usize>,
    /// `0` sends the tail and stops; the default keeps the connection open and follows.
    #[serde(default)]
    follow: Option<String>,
}

/// Is this query value telling the stream not to follow? Spelled as text because a query string is
/// text, and `?follow=0` is what a shell or a URL bar produces.
fn switched_off(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("0") | Some("false") | Some("no")
    )
}

/// Which kinds a `kind=` asks for, or the answer to give a value that names no log.
fn log_kinds(wanted: Option<&str>) -> Result<&'static [&'static str], Response> {
    match wanted.unwrap_or(live::ACCESS) {
        live::ACCESS => Ok(&[live::ACCESS][..]),
        live::ERROR => Ok(&[live::ERROR][..]),
        "both" => Ok(&[live::ACCESS, live::ERROR][..]),
        other => Err(err(
            StatusCode::BAD_REQUEST,
            &format!("`{other}` is not a log; `kind` is `access`, `error`, or `both`"),
        )),
    }
}

fn line_json(line: &live::Line) -> serde_json::Value {
    json!({"seq": line.seq, "kind": line.kind, "text": line.text})
}

/// The event's name is the kind (`access` / `error`), so a viewer that asked for `both` knows which
/// log a line came from without guessing at the text — an access line is not always the
/// IP-address-prefixed shape (`access_log.format: json` starts one with `{`).
fn line_event(line: &live::Line) -> Event {
    Event::default()
        .event(line.kind)
        .id(line.seq.to_string())
        .data(line.text.clone())
}

fn json_event(name: &str, body: &serde_json::Value) -> Event {
    Event::default()
        .event(name)
        .json_data(body)
        .expect("an object of strings and numbers always serialises")
}

/// `GET /logs` — the newest lines this process still holds, oldest first.
///
/// The file is the history; this is what the process remembers, which is also the only answer
/// there is for an access log with no `file` and for the error log (both go to stderr). Lines
/// written before this process started, or by the process a `--upgrade` replaced, are not here —
/// `docs/07-admin-api.md` says how big the ring is.
async fn logs(Query(query): Query<LogQuery>) -> Response {
    let kinds = match log_kinds(query.kind.as_deref()) {
        Ok(kinds) => kinds,
        Err(response) => return response,
    };
    let want = query.tail.unwrap_or(100).clamp(1, live::CAPACITY);
    let mut lines = Vec::new();
    for kind in kinds {
        lines.extend(live::tail(kind, want));
    }
    lines.sort_by_key(|line| line.seq);
    let body = json!({
        "kinds": kinds,
        "capacity": live::CAPACITY,
        "held": {
            "access": live::held(live::ACCESS),
            "error": live::held(live::ERROR),
        },
        "lines": lines.iter().map(|line| line_json(line)).collect::<Vec<_>>(),
    });
    Json(body).into_response()
}

/// `GET /logs/stream` — the same lines, pushed as server-sent events.
///
/// Three things make it usable rather than merely live: it starts from the tail instead of from
/// now, `Last-Event-ID` resumes from the sequence the client stopped at, and a viewer that falls
/// behind is told how many lines it missed instead of quietly reading a log with holes in it.
/// The fan-out is lossy on purpose — nobody watching a log gets to slow one down.
async fn logs_stream(headers: HeaderMap, Query(query): Query<LogQuery>) -> Response {
    let kinds = match log_kinds(query.kind.as_deref()) {
        Ok(kinds) => kinds,
        Err(response) => return response,
    };
    let want = query.tail.unwrap_or(100).clamp(1, live::CAPACITY);
    let follow = !switched_off(query.follow.as_deref());
    // A reconnect names the line it stopped at; a first open asks for the tail.
    let after = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    // Listen before reading the ring: a line published in between waits in the receiver's queue
    // and is filtered out by sequence below, so the seam between history and live loses nothing.
    let mut receiver = live::subscribe();
    let (replay, dropped) = match after {
        Some(seq) => {
            let mut lines = Vec::new();
            let mut dropped = 0;
            for kind in kinds {
                let replay = live::since(kind, seq);
                lines.extend(replay.lines);
                dropped += replay.dropped;
            }
            lines.sort_by_key(|line| line.seq);
            (lines, Some(dropped))
        }
        None => {
            let mut lines = Vec::new();
            for kind in kinds {
                lines.extend(live::tail(kind, want));
            }
            lines.sort_by_key(|line| line.seq);
            (lines, None)
        }
    };
    let (sender, body) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
    let hello = json!({
        "kinds": kinds,
        "capacity": live::CAPACITY,
        "held": {
            "access": live::held(live::ACCESS),
            "error": live::held(live::ERROR),
        },
        "follow": follow,
        "resumed": after.is_some(),
    });
    tokio::spawn(async move {
        // The client hanging up closes the receiver, and every `send` below then fails: that is
        // how this task learns the browser is gone, without a watch channel for it.
        let mut last = after.unwrap_or(0);
        if sender.send(Ok(json_event("hello", &hello))).await.is_err() {
            return;
        }
        if dropped.is_some_and(|lost| lost > 0) {
            let gap = json!({"dropped": dropped, "since": after});
            if sender.send(Ok(json_event("gap", &gap))).await.is_err() {
                return;
            }
        }
        for line in replay {
            if line.seq <= last {
                continue;
            }
            last = line.seq;
            if sender.send(Ok(line_event(&line))).await.is_err() {
                return;
            }
        }
        if !follow {
            return;
        }
        loop {
            match receiver.recv().await {
                Ok(line) => {
                    // Sequence, not identity: the ring and the queue both carry a line the client
                    // may already have.
                    if line.seq <= last {
                        continue;
                    }
                    last = line.seq;
                    if !kinds.contains(&line.kind) {
                        continue;
                    }
                    if sender.send(Ok(line_event(&line))).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(lost)) => {
                    let gap = json!({"dropped": lost, "since": last});
                    if sender.send(Ok(json_event("gap", &gap))).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    axum::response::sse::Sse::new(ReceiverStream::new(body))
        // A comment every 15s: a browser cannot tell a dead stream from a quiet one, and neither
        // can anything in between that decides an idle connection may go.
        .keep_alive(
            KeepAlive::new()
                .interval(std::time::Duration::from_secs(15))
                .text("ping"),
        )
        .into_response()
}

/// `{"error": "..."}` with a status.
fn err(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// Bind the management port, waiting out the process a binary upgrade is retiring.
///
/// The fd handover moves pingora's own listener sockets; this one belongs to axum, so during an
/// upgrade the old process still holds it while it drains. Failing once and returning would leave a
/// process that proxies for weeks with no management API at all, noticed only the day someone reaches
/// for `/ui/` -- so wait for the port, and only then give up.
async fn bind_waiting(
    listen: &str,
    wait: Duration,
    shutdown: &mut ShutdownWatch,
) -> Option<TcpListener> {
    let deadline = tokio::time::Instant::now() + wait;
    let mut waiting = false;
    loop {
        match TcpListener::bind(listen).await {
            Ok(listener) => return Some(listener),
            Err(e) => {
                if tokio::time::Instant::now() >= deadline {
                    // A management port we cannot bind must not take the proxy down with it.
                    log::error!("admin: cannot bind {listen}: {e}");
                    return None;
                }
                if !waiting {
                    // Once, not every 500ms: the wait is expected during an upgrade.
                    log::warn!(
                        "admin: {listen} is still held ({}); waiting up to {}s for the process \
                         being upgraded to let go",
                        e,
                        wait.as_secs()
                    );
                    waiting = true;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    // Stopped before the port came free: there is nothing to serve.
                    _ = shutdown.changed() => return None,
                }
            }
        }
    }
}

/// The `ETag` for a configuration version, quoted as the spec wants.
fn etag(version: u64) -> String {
    format!("\"{version}\"")
}

/// Source address, and nothing else.
///
/// An address that is not in `server.admin.allow` gets the same flat refusal whether or not a token
/// is configured, so a scan from an unlisted host does not learn that there is an API behind the
/// port, let alone which token fits. This is the whole gate for `/login`, which is the one endpoint
/// that answers before there is a credential to check.
async fn gate(State(state): State<Arc<AdminState>>, req: Request, next: Next) -> Response {
    if !state.socket {
        match req.extensions().get::<ConnectInfo<SocketAddr>>() {
            Some(info) if state.allow.iter().any(|net| net.contains(&info.0.ip())) => {}
            Some(info) => {
                return err(
                    StatusCode::FORBIDDEN,
                    &format!("{} is not in `server.admin.allow`", info.0.ip()),
                );
            }
            // A TCP listener that reports no peer address cannot be checked against the list, and
            // "could not check" is not the same thing as "allowed".
            None => {
                return err(
                    StatusCode::FORBIDDEN,
                    "no source address to check against `server.admin.allow`",
                );
            }
        }
    }
    next.run(req).await
}

/// How a request arrived: what the caller proved, whether it may write, and -- for a browser with a
/// session cookie -- the CSRF value a mutation has to carry back.
struct Caller {
    name: String,
    role: AdminRole,
    /// `token`, `session`, or `anonymous`: reported by `/whoami` so the page knows whether it has a
    /// session of its own to end.
    via: &'static str,
    csrf: Option<String>,
}

/// Credential, then whether that credential may write, then -- for a cookie -- whether the request
/// proved it came from the page.
async fn authenticate(
    State(state): State<Arc<AdminState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let caller = match who_calls(&state, &req) {
        Ok(caller) => caller,
        Err(refusal) => return refusal,
    };
    let who = caller.name.clone();
    let role = caller.role;
    // A cookie leaves the browser on its own, so a page under someone else's origin can get the
    // browser to send it along with a write. The header is the part that page cannot set, which is
    // why a mutation has to carry the session's CSRF value in it. Reads change nothing, so they do
    // not need it.
    if let Some(csrf) = &caller.csrf
        && !reads_only(req.method())
        && !secret_matches(
            req.headers()
                .get(CSRF_HEADER)
                .and_then(|value| value.to_str().ok())
                .unwrap_or(""),
            csrf,
        )
    {
        return err(
            StatusCode::FORBIDDEN,
            "the session's CSRF token is missing or wrong: a request that changes something has to \
             send `X-CSRF-Token` with the value in the `orbweb_csrf` cookie",
        );
    }
    // A read-only credential is authenticated, so the answer is 403 and not 401: what it lacks is
    // permission, not proof.
    if role == AdminRole::Viewer && !reads_only(req.method()) {
        return err(
            StatusCode::FORBIDDEN,
            &format!(
                "`{who}` is a read-only credential (role: viewer); this needs a token whose role is \
                 admin"
            ),
        );
    }
    // The same answer, for the one caller that has to know it before it renders anything: the Web
    // UI asks `/whoami` once and hides the write controls for a `viewer` instead of letting someone
    // press a button and read a 403.
    // The address the API believes the caller has, which with `real_ip_from` set is the browser
    // behind the front rather than the front -- the same rule the login throttle follows, so
    // `/whoami` is how an operator sees whether that setting is configured the way they meant.
    let address = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|_| client_address(&req, &state.trusted).to_string());
    req.extensions_mut().insert(Whoami {
        name: who.clone(),
        role: match role {
            AdminRole::Admin => "admin",
            AdminRole::Viewer => "viewer",
        },
        via: caller.via,
        address,
    });
    // What the audit log records when the caller does not say who it is: the credential's configured
    // `name`, so a shared CI token's writes are still attributable to the job that holds it.
    if !req.headers().contains_key(ACTOR_HEADER) {
        if let Ok(value) = HeaderValue::from_str(&who) {
            req.headers_mut().insert(ACTOR_HEADER, value);
        }
    }
    next.run(req).await
}

/// Who this request says it is: a bearer header the caller put there, a session cookie the browser
/// sent, or -- when no credentials are configured at all -- the anonymous admin that the port itself
/// is the access control for.
///
/// The header wins when both are present: someone who pasted a token into the page means that token
/// to be the credential, and a wrong one should say so rather than quietly fall back to a cookie.
fn who_calls(state: &AdminState, req: &Request) -> Result<Caller, Response> {
    if state.creds.is_empty() {
        return Ok(Caller {
            name: "anonymous".to_string(),
            role: AdminRole::Admin,
            via: "anonymous",
            csrf: None,
        });
    }
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if let Some(given) = given.filter(|value| value.starts_with("Bearer ")) {
        return match state
            .creds
            .iter()
            .find(|cred| matches_token(given, &cred.token))
        {
            Some(cred) => Ok(Caller {
                name: cred.name.clone(),
                role: cred.role,
                via: "token",
                csrf: None,
            }),
            None => Err(unauthorized()),
        };
    }
    match cookie_value(req, SESSION_COOKIE).and_then(|id| state.sessions.resolve(&id)) {
        Some(session) => Ok(Caller {
            name: session.cred,
            role: session.role,
            via: "session",
            csrf: Some(session.csrf),
        }),
        // No header and no live cookie: the same 401 a missing token gets, so the page's one
        // reaction -- clear what it thinks it knows and show the form -- covers both.
        None => Err(unauthorized()),
    }
}

/// The 401 every refused caller gets. `WWW-Authenticate: Bearer` is a lie to a browser whose cookie
/// just expired, but it is the same lie the API has always told, and nothing keys off it.
fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
        "missing or wrong bearer token\n",
    )
        .into_response()
}

/// The methods that cannot change anything, and so need no CSRF proof.
fn reads_only(method: &Method) -> bool {
    matches!(method, &Method::GET | &Method::HEAD)
}

/// One cookie's value from this request, if it sent one.
fn cookie_value(req: &Request, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    req.headers()
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .map(str::trim)
        .find_map(|pair| pair.strip_prefix(prefix.as_str()).map(str::to_string))
}

/// The peer address for the login counters. A unix socket has none, and there the socket's own mode
/// is the access control, so all of its logins share one counter.
fn peer_address(req: &Request) -> std::net::IpAddr {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
}
/// The address to throttle and to name in the log. The peer unless a proxy the configuration trusts
/// says otherwise: `X-Forwarded-For` is read from the right, and the first address that is not
/// itself trusted is the client as that proxy saw it. Everything trusted gets skipped, so a front
/// that appends to a chain it did not write cannot make an unrelated address look like the client.
///
/// Nothing that *authorises* a request goes through here -- `allow` and the tokens read the peer,
/// which is the one thing a client cannot put in a header.
fn client_address(req: &Request, trusted: &[IpNet]) -> std::net::IpAddr {
    let peer = peer_address(req);
    if trusted.is_empty() || !trusted.iter().any(|net| net.contains(&peer)) {
        return peer;
    }
    let chain = req
        .headers()
        .get_all("X-Forwarded-For")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|hop| hop.trim().parse::<std::net::IpAddr>().ok())
        .collect::<Vec<_>>();
    forwarded_client(&chain, trusted, peer)
}

/// The same walk without a request in the way: the chain as it arrived, right to left, first
/// address the trusted set does not cover. A chain that is nothing but trusted addresses (a front
/// that appended its own loopback to a header the client forged) says nothing about the client, so
/// the peer it came from is the honest answer.
fn forwarded_client(
    chain: &[std::net::IpAddr],
    trusted: &[IpNet],
    peer: std::net::IpAddr,
) -> std::net::IpAddr {
    chain
        .iter()
        .rev()
        .find(|ip| !trusted.iter().any(|net| net.contains(*ip)))
        .copied()
        .unwrap_or(peer)
}

/// Compare without a short-circuiting byte loop: a wrong token then leaks only its length.
fn matches_token(header_value: &str, token: &str) -> bool {
    let Some(given) = header_value.strip_prefix("Bearer ") else {
        return false;
    };
    secret_matches(given, token)
}

/// The constant-time comparison behind both the bearer token and the CSRF header.
fn secret_matches(given: &str, want: &str) -> bool {
    let (given, want) = (given.as_bytes(), want.as_bytes());
    if given.len() != want.len() {
        return false;
    }
    given
        .iter()
        .zip(want)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

#[derive(Deserialize)]
struct LoginBody {
    /// Verbatim from `server.admin.token` or one `tokens[].token`. There is no username: the
    /// credential's configured `name` says who this is, and its `role` comes with it.
    token: String,
}

/// `POST /login`: trade a token for a session cookie, so a browser can hold the page open without
/// keeping the credential in its own storage -- where every script on the origin could read it, and
/// where it would outlive the tab.
async fn login(State(state): State<Arc<AdminState>>, req: Request) -> Response {
    let address = client_address(&req, &state.trusted);
    if let Some(wait) = state.sessions.retry_after(address) {
        let secs = wait.as_secs().max(1).to_string();
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, secs.clone())],
            Json(json!({
                "error": format!(
                    "{address} has failed too many logins in the last minute; try again in {secs}s"
                ),
                "retry_after": secs,
            })),
        )
            .into_response();
    }
    if state.creds.is_empty() {
        return err(
            StatusCode::CONFLICT,
            "no credentials are configured (`server.admin.token` and `tokens` are both absent): the \
             port itself is the access control, so there is nothing to log in with",
        );
    }
    // Read the body by hand rather than through an extractor: the counter is checked first, so a
    // wall of garbage cannot make this endpoint do more work than a comparison.
    let bytes = match axum::body::to_bytes(req.into_body(), 8 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return err(
                StatusCode::BAD_REQUEST,
                "the request body could not be read",
            );
        }
    };
    let Ok(body) = serde_json::from_slice::<LoginBody>(&bytes) else {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "expected `{\"token\":\"<one of server.admin's tokens>\"}`",
        );
    };
    let Some(cred) = state
        .creds
        .iter()
        .find(|cred| secret_matches(&body.token, &cred.token))
    else {
        state.sessions.failure(address);
        log::warn!("admin: login refused for {address}");
        return err(
            StatusCode::UNAUTHORIZED,
            "that is not one of the tokens in `server.admin`",
        );
    };
    state.sessions.success(address);
    let Some(issued) = state.sessions.issue(&cred.name, cred.role) else {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "no randomness for a session id",
        );
    };
    let max_age = issued.max_age_in.as_secs();
    // `Lax`, not `Strict`: a link to the page from a chat message should still be the page you are
    // logged into, and a cross-site *sub*request (the CSRF case) is what Lax already refuses.
    let session_cookie = format!(
        "{SESSION_COOKIE}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}",
        issued.id
    );
    let csrf_cookie = format!(
        "{CSRF_COOKIE}={}; Path=/; SameSite=Lax; Max-Age={max_age}",
        issued.csrf
    );
    log::info!(
        "admin: `{}` logged in from {address} (role {}, session for {}s)",
        cred.name,
        cred.role.name(),
        max_age
    );
    (
        StatusCode::OK,
        // `AppendHeaders`, not a plain tuple: two cookies share one header name, and the tuple form
        // would let the second replace the first.
        axum::response::AppendHeaders([
            (header::SET_COOKIE, session_cookie),
            (header::SET_COOKIE, csrf_cookie),
        ]),
        Json(json!({
            "ok": true,
            "name": cred.name,
            "role": match cred.role {
                AdminRole::Admin => "admin",
                AdminRole::Viewer => "viewer",
            },
            "via": "session",
            // Also in the body: the page can read the cookie too, but this way it does not have to
            // parse `document.cookie` to send the header on its first write.
            "csrf": issued.csrf,
            "expires_in": max_age,
        })),
    )
        .into_response()
}

/// `POST /logout`: forget this session and expire both cookies. A bearer-token caller revokes
/// nothing of course -- it is told as much -- but it leaves with the same two expired cookies, so a
/// browser that logged in and then also pasted a token is not left carrying a live session.
async fn logout(State(state): State<Arc<AdminState>>, req: Request) -> Response {
    let revoked = match cookie_value(&req, SESSION_COOKIE) {
        Some(id) => state.sessions.revoke(&id),
        None => false,
    };
    (
        StatusCode::OK,
        axum::response::AppendHeaders([
            (
                header::SET_COOKIE,
                format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"),
            ),
            (
                header::SET_COOKIE,
                format!("{CSRF_COOKIE}=; Path=/; SameSite=Lax; Max-Age=0"),
            ),
        ]),
        Json(json!({ "ok": true, "revoked": revoked })),
    )
        .into_response()
}

/// `{"ok": true, "version": …}` for an accepted change, plus what it did.
fn accepted(version: u64, sites_before: usize, sites_after: usize) -> Response {
    Json(json!({
        "ok": true,
        "version": version,
        "sites_before": sites_before,
        "sites_after": sites_after,
    }))
    .into_response()
}

/// Run one change past the `Applier` and turn its answer into a response.
fn apply(state: &Arc<AdminState>, source: Source<'_>, what: &str, actor: &str) -> Response {
    match state.applier.apply(source, actor) {
        Ok(applied) => {
            log::info!(
                "admin {what}: configuration {version} applied by `{actor}`",
                version = applied.version
            );
            accepted(applied.version, applied.sites_before, applied.sites_after)
        }
        Err(reject) => {
            let status = match reject {
                Reject::Structural(_) => StatusCode::CONFLICT,
                Reject::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            };
            log::warn!("admin {what} refused: {}", reject.message());
            err(status, &reject.message())
        }
    }
}

/// Who a change goes into the audit log under. `authenticate` fills this header with the name of
/// the credential that got through, so the fallback is only reachable if the middleware is bypassed.
fn actor(headers: &HeaderMap) -> String {
    headers
        .get(ACTOR_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "anonymous".to_string())
}

/// `GET /status` — what is running, and which backends are currently marked down.
async fn status(State(state): State<Arc<AdminState>>) -> Response {
    let sites = state
        .applier
        .sites()
        .into_iter()
        .map(|(listen, sites)| json!({ "listen": listen, "sites": sites }))
        .collect::<Vec<_>>();
    let cache = crate::cache::handle().map(|store| {
        json!({
            "entries": store.entry_count(),
            "bytes_held": store.bytes_held(),
            "budget": store.budget(),
        })
    });
    Json(json!({
        "version": state.applier.version(),
        "pid": std::process::id(),
        "uptime_secs": state.started.elapsed().as_secs(),
        "config": state.applier.path().display().to_string(),
        "listeners": sites,
        "upstreams": state.pools.status(),
        "cache": cache,
    }))
    .into_response()
}

/// `GET /config` — the entry file as it is on disk, with the version as its `ETag`.
async fn get_config(State(state): State<Arc<AdminState>>) -> Response {
    match state.applier.file_text() {
        Ok(text) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("text/yaml")),
                (
                    header::ETAG,
                    HeaderValue::from_str(&etag(state.applier.version()))
                        .unwrap_or_else(|_| HeaderValue::from_static("\"0\"")),
                ),
            ],
            text,
        )
            .into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

#[derive(Deserialize)]
struct RollbackBody {
    version: u64,
}

/// `POST /check` — validate a body as the entry file; nothing is written or swapped.
async fn check(State(state): State<Arc<AdminState>>, body: String) -> Response {
    let errors = state.applier.check_text(&body);
    if errors.is_empty() {
        Json(json!({ "ok": true })).into_response()
    } else {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "ok": false, "errors": errors })),
        )
            .into_response()
    }
}

/// `PUT /config` — replace the entry file. `If-Match` is required so a Web UI holding a stale
/// copy cannot silently overwrite a change made underneath it.
async fn put_config(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Some(stale) = precondition(&state, &headers) {
        return stale;
    }
    apply(&state, Source::Text(&body), "PUT /config", &actor(&headers))
}

/// The `If-Match` every write needs: `Some(response)` when the caller is holding a stale copy.
/// The version is the one `GET /config` returned as its `ETag`, so a UI's read-modify-write
/// either lands on the configuration it read or is refused instead of overwriting someone else.
fn precondition(state: &Arc<AdminState>, headers: &HeaderMap) -> Option<Response> {
    let current = state.applier.version();
    let given = headers
        .get(header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(str::trim);
    match given {
        // `*` means "I know the file may have moved, write it anyway".
        Some("*") => None,
        Some(value) if value.trim_matches('"') == current.to_string() => {
            // The version only moves when something is applied. An edit made in an editor is on
            // the disk but not applied yet -- with `watch_config: 0`, the default, nothing applies
            // it -- so writing now would delete that edit and answer `200` while doing it. That is
            // the accident `If-Match` exists to prevent, so the check looks at the files as well
            // as at the number.
            if state.applier.config_changed() {
                return Some(err(
                    StatusCode::PRECONDITION_FAILED,
                    &format!(
                        "the configuration files on disk changed since version {current} was \
                         applied, and that edit has not been applied yet: GET /config to read what \
                         is there now, POST /reload to apply it, or send `If-Match: *` to \
                         overwrite regardless"
                    ),
                ));
            }
            None
        }
        Some(_) | None => Some(err(
            StatusCode::PRECONDITION_FAILED,
            &format!(
                "this write needs `If-Match` with the current version (now {current}); \
                 GET /config first, or send `If-Match: *` to overwrite regardless"
            ),
        )),
    }
}

#[derive(Deserialize)]
struct ServersBody {
    servers: Vec<ServerEntry>,
}

/// `PUT /upstreams/{name}/servers` `{"servers": ["127.0.0.1:9001",
/// {"addr": "127.0.0.1:9002", "weight": 2}]}` — take backends out of a pool or put them back.
///
/// The file that defines the upstream is edited, not the running memory alone: the next
/// `--upgrade` or restart has to come up with the same pool the operator just asked for. Only
/// that one list's lines are rewritten, so the comments and the other keys of the entry stay as
/// they were written.
async fn put_servers(
    State(state): State<Arc<AdminState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<ServersBody>,
) -> Response {
    if let Some(stale) = precondition(&state, &headers) {
        return stale;
    }
    if body.servers.is_empty() {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "`servers` needs at least one address: an empty pool answers 502 for every request",
        );
    }
    let found = match locate(
        &state,
        "upstream",
        &name,
        |text, name| defines_key(text, name, "upstreams"),
        edit::servers_span,
    ) {
        Ok(Some(found)) => found,
        Ok(None) => return not_found(&state, "upstream", &name),
        Err(response) => return response,
    };
    let (path, text, span) = found;
    let block = edit::servers_block(&body.servers, span.key_indent, span.item_indent);
    let edited = edit::splice(&text, &span.span, &block);
    let what = format!("PUT /upstreams/{name}/servers");
    let response = if path == state.applier.path() {
        apply(&state, Source::Text(&edited), &what, &actor(&headers))
    } else {
        apply_edit(&state, &path, &edited, &what, &actor(&headers))
    };
    // Say what the pool is now, so the caller does not need a second round trip to confirm it.
    match response {
        response if response.status().is_success() => {
            let version = state.applier.version();
            Json(json!({
                "ok": true,
                "version": version,
                "upstream": name,
                "servers": body.servers.iter().map(ServerEntry::addr).collect::<Vec<_>>(),
            }))
            .into_response()
        }
        other => other,
    }
}

/// `GET /sites/{name}` — one site, as its own YAML document, with the file that defines it in
/// `X-Orbweb-File`. The text is the file's own lines, so comments the operator left inside the
/// entry are still there; the `ETag` is the configuration version `PUT` will need.
async fn get_site(State(state): State<Arc<AdminState>>, Path(name): Path<String>) -> Response {
    let (path, text, span) = match locate(&state, "site", &name, defines_site, edit::site_span) {
        Ok(Some(found)) => found,
        Ok(None) => return not_found(&state, "site", &name),
        Err(response) => return response,
    };
    let block = text
        .lines()
        .skip(span.span.start)
        .take(span.span.end - span.span.start)
        .collect::<Vec<_>>()
        .join("\n");
    let version = etag(state.applier.version());
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("text/yaml")),
            (
                header::ETAG,
                HeaderValue::from_str(&version)
                    .unwrap_or_else(|_| HeaderValue::from_static("\"0\"")),
            ),
            (
                HEADER_FILE,
                HeaderValue::from_str(&path.display().to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("?")),
            ),
        ],
        format!("{block}\n"),
    )
        .into_response()
}

/// `PUT /sites/{name}` — one site's YAML, replacing that site's entry in the file that defines it.
///
/// The body is re-serialized into the file, so key order and values survive but a comment in the
/// request body does not; the rest of the file, comments included, is not rewritten. A preview is
/// the caller's job: splice the new entry into the text from `GET` and post that to `POST /check`.
async fn put_site(
    State(state): State<Arc<AdminState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Some(stale) = precondition(&state, &headers) {
        return stale;
    }
    let site = match one_site_yaml(&body) {
        Ok(site) => site,
        Err(response) => return response,
    };
    match site.get("name").and_then(Yaml::as_str) {
        Some(found) if found == name => {}
        Some(found) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!(
                    "the body's `name` is `{found}`, the path says `{name}`: renaming a site means \
                     writing the new one and removing the old, not editing this one"
                ),
            );
        }
        None => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "the body has no `name`, which is how the site to replace is chosen",
            );
        }
    }

    let (path, text, span) = match locate(&state, "site", &name, defines_site, edit::site_span) {
        Ok(Some(found)) => found,
        Ok(None) => return not_found(&state, "site", &name),
        Err(response) => return response,
    };
    // The caller's own text, not a re-render of what it parsed: a comment typed into the editor
    // has to come back out of the file, which is the whole point of editing one entry at a time.
    // The one thing the file keeps for itself is the entry's `&anchor`, which `*anchor` elsewhere
    // in the file resolves through.
    let block = edit::site_text(&body, span.item_indent, span.anchor.as_deref());
    let edited = edit::splice(&text, &span.span, &block);
    let what = format!("PUT /sites/{name}");
    let response = if path == state.applier.path() {
        apply(&state, Source::Text(&edited), &what, &actor(&headers))
    } else {
        apply_edit(&state, &path, &edited, &what, &actor(&headers))
    };
    if response.status().is_success() {
        Json(json!({
            "ok": true,
            "version": state.applier.version(),
            "site": name,
            "file": path.display().to_string(),
        }))
        .into_response()
    } else {
        response
    }
}

/// Read a request body as exactly one site: a bare mapping (`name: …`) or the one-item list
/// `GET /sites/{name}` returns, so the text a client read is the text it can write back. Shared by
/// `PUT /sites/{name}` and `POST /check/site`, which must refuse the same shapes for the same
/// reasons or a body that checks is not a body that saves.
fn one_site_yaml(body: &str) -> Result<Yaml, Response> {
    let doc: Yaml = match serde_yaml_ng::from_str(body) {
        Ok(doc) => doc,
        Err(e) => {
            return Err(err(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!("the body is not a YAML document: {e}"),
            ));
        }
    };
    match &doc {
        Yaml::Mapping(map) => Ok(Yaml::Mapping(map.clone())),
        Yaml::Sequence(items) if items.len() == 1 => Ok(items[0].clone()),
        Yaml::Sequence(items) => Err(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!(
                "the body is {} sites; PUT /sites/{{name}} takes one, PUT /config takes the file",
                items.len()
            ),
        )),
        _ => Err(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the body must be a site mapping (`name: …`) or a list holding exactly one",
        )),
    }
}

/// Who got past [`authenticate`], attached to the request for `GET /whoami`. On a unix socket
/// there is no source address to report, which is the truth rather than a gap: the socket's own
/// permissions are what let this caller through.
#[derive(Clone)]
struct Whoami {
    name: String,
    role: &'static str,
    /// How this caller authenticated: `token`, `session`, or `anonymous`. The page shows a 退出
    /// button for the first of those only when it is `session` -- there is nothing to end otherwise.
    via: &'static str,
    address: Option<String>,
}

/// `GET /whoami`: the credential that just authenticated, and nothing else. Deliberately not a
/// guess from the token -- it is what the middleware already decided.
async fn whoami(Extension(who): Extension<Whoami>) -> Response {
    Json(json!({
        "name": who.name,
        "role": who.role,
        "via": who.via,
        "address": who.address,
    }))
    .into_response()
}

/// `GET /sites`: one row per `sites:` entry in the files the running configuration reads, with the
/// two things a list cannot leave out -- whether the block is actually live, and which file a write
/// would edit. `GET /status` counts sites per listener; this is the row-level view the UI needs.
async fn list_sites(State(state): State<Arc<AdminState>>) -> Response {
    let cfg = match Config::load(state.applier.path()) {
        Ok(cfg) => cfg,
        Err(errors) => return err(StatusCode::UNPROCESSABLE_ENTITY, &errors.join("; ")),
    };
    let stale = state.applier.stale_files();
    // One read per file, then a name lookup per site: the same scan `locate` does, for every name
    // at once instead of one at a time.
    let defined_in: Vec<(PathBuf, Vec<String>)> = state
        .applier
        .files()
        .into_iter()
        .filter_map(|file| {
            let text = std::fs::read_to_string(&file).ok()?;
            site_names_in(&text).map(|names| (file, names))
        })
        .collect();
    let sites = cfg
        .sites
        .iter()
        .map(|site| {
            let defined = defined_in
                .iter()
                .find(|(_, names)| names.iter().any(|n| n == &site.name));
            let mut upstreams: Vec<&str> = site
                .locations
                .iter()
                .filter_map(|loc| loc.upstream.as_deref())
                .collect();
            upstreams.sort_unstable();
            upstreams.dedup();
            json!({
                "name": site.name,
                "server_names": site.server_names,
                "listen": site.listen,
                "default_site": site.default_site,
                "enabled": site.enabled,
                // On disk but not in the tables: someone edited a fragment and no reload has
                // taken it. Saying so here is cheaper than a request hitting the old routing.
                "live": defined.is_some_and(|(path, _)| !stale.contains(path)),
                "locations": site.locations.len(),
                "upstreams": upstreams,
                "auto_tls": site.auto_tls,
                "max_body_size": site.max_body_size,
                "file": defined
                    .map(|(path, _)| path.display().to_string())
                    .unwrap_or_else(|| state.applier.path().display().to_string()),
            })
        })
        .collect::<Vec<_>>();
    Json(json!({ "sites": sites })).into_response()
}

/// The `name:` of every `sites:` entry in one file's text.
fn site_names_in(text: &str) -> Option<Vec<String>> {
    serde_yaml_ng::from_str::<Yaml>(text).ok().and_then(|doc| {
        doc.get("sites").and_then(Yaml::as_sequence).map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("name").and_then(Yaml::as_str).map(str::to_string))
                .collect()
        })
    })
}

#[derive(Deserialize)]
struct EnabledBody {
    enabled: bool,
}

/// `PUT /sites/{name}/enabled`: the one field worth a button of its own, because "take this site
/// out of service" happens at 3am, and rewriting the whole block from a form to do it would strip
/// every comment out of the file. So this edits the one key.
async fn put_site_enabled(
    State(state): State<Arc<AdminState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<EnabledBody>,
) -> Response {
    if let Some(stale) = precondition(&state, &headers) {
        return stale;
    }
    let (path, text, span) = match locate(&state, "site", &name, defines_site, edit::site_span) {
        Ok(Some(found)) => found,
        Ok(None) => return not_found(&state, "site", &name),
        Err(response) => return response,
    };
    let block = text
        .lines()
        .skip(span.span.start)
        .take(span.span.end - span.span.start)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let replacement = match edit::set_enabled(&block, body.enabled) {
        Ok(block) => block,
        Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, &e),
    };
    let edited = edit::splice(&text, &span.span, &replacement);
    if edited == text {
        // Already in that state: no version for a change that changed nothing.
        return Json(json!({
            "ok": true,
            "unchanged": true,
            "version": state.applier.version(),
            "site": name,
            "enabled": body.enabled,
        }))
        .into_response();
    }
    let what = format!("PUT /sites/{name}/enabled");
    let response = if path == state.applier.path() {
        apply(&state, Source::Text(&edited), &what, &actor(&headers))
    } else {
        apply_edit(&state, &path, &edited, &what, &actor(&headers))
    };
    if response.status().is_success() {
        Json(json!({
            "ok": true,
            "version": state.applier.version(),
            "site": name,
            "enabled": body.enabled,
            "file": path.display().to_string(),
        }))
        .into_response()
    } else {
        response
    }
}

#[derive(Deserialize)]
struct CheckSiteBody {
    name: String,
    text: String,
}

/// `POST /check/site` — is this block a legal replacement for that site, in the configuration that
/// is actually running? Validating a block on its own would miss the two failures that matter
/// here: an `upstream:` that names nothing, and a listener id that does not exist.
async fn check_site(
    State(state): State<Arc<AdminState>>,
    Json(body): Json<CheckSiteBody>,
) -> Response {
    let site = match one_site_yaml(&body.text) {
        Ok(site) => site,
        Err(response) => return response,
    };
    match site.get("name").and_then(Yaml::as_str) {
        Some(found) if found == body.name => {}
        Some(found) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!(
                    "the body's `name` is `{found}`, the request names `{}`: checking a new site \
                     means checking the whole file with it added",
                    body.name
                ),
            );
        }
        None => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "the body has no `name`, which is the site being replaced",
            );
        }
    }
    let (path, text, span) = match locate(&state, "site", &body.name, defines_site, edit::site_span)
    {
        Ok(Some(found)) => found,
        Ok(None) => return not_found(&state, "site", &body.name),
        Err(response) => return response,
    };
    let block = edit::site_text(&body.text, span.item_indent, span.anchor.as_deref());
    let edited = edit::splice(&text, &span.span, &block);
    let errors = state.applier.check_file_edit(&path, &edited);
    if errors.is_empty() {
        Json(json!({ "ok": true })).into_response()
    } else {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "ok": false, "errors": errors })),
        )
            .into_response()
    }
}

/// `GET /certs`: which certificate answers which SNI, and how long it has left.
///
/// The store is the only place that knows: a listener is configured with one pair, but a
/// connection is served from this table, so "why did that client get the wrong certificate" can
/// only be answered from here. `sni_unmatched` counts handshakes that asked for a name with no
/// entry and got the listener's own certificate — a site added without a certificate shows up
/// there before anyone files a ticket about it.
async fn list_certs(State(state): State<Arc<AdminState>>) -> Response {
    let store = state.certs.snapshot();
    let certs: Vec<_> = store
        .iter()
        .map(|(name, pair)| {
            json!({
                "name": name,
                "names": pair.names,
                "issuer": pair.issuer(),
                "serial": pair.serial(),
                "not_after": pair.not_after_unix(),
                "seconds_left": pair.seconds_left(),
                // Who owns this entry: `auto_tls` renews what it issued, a reload replaces what a
                // `sites[].tls` points at, and a listener's own pair answers until something with a
                // name on it shows up. Without this, "why is this certificate still here after I
                // removed the site" has no answer in the API.
                "source": pair.origin().as_str(),
            })
        })
        .collect();
    let mut body = json!({
        "sni_unmatched": state.certs.unmatched_count(),
        "certificates": certs,
    });
    // With auto_tls on, half the answer is what is *not* here yet. A site whose order keeps failing
    // has no entry in `certificates` at all, so the endpoint would read as "nothing configured"
    // exactly when something is wrong; `planned` names the sites we are working on and `pending`
    // says what the last attempt got back and when the next one runs.
    if let Some(acme) = &state.acme {
        body["renew_before_secs"] = acme.renew_before_secs().into();
        body["pending"] = acme.status();
        body["planned"] = serde_json::Value::Array(
            acme.planned()
                .into_iter()
                .map(|site| {
                    // The same test the sweep applies: a pair under the primary name counts only
                    // when it carries every name the site is configured with *and* orbweb issued it.
                    // The listener's own `tls.cert` answering for the name is not the site's
                    // certificate, and does not make its first order any less outstanding.
                    let need = acme.need(&site);
                    json!({
                        "site": site.site,
                        "names": site.names,
                        "issued": !matches!(need, crate::acme::Need::AwaitingFirstOrder),
                        "awaiting_first_order": matches!(
                            need,
                            crate::acme::Need::AwaitingFirstOrder
                        ),
                        "renewing": match &need {
                            crate::acme::Need::Renew(why) => json!(*why),
                            _ => serde_json::Value::Null,
                        },
                    })
                })
                .collect(),
        );
    }
    Json(body).into_response()
}

#[derive(Deserialize)]
struct LogLevelBody {
    level: String,
    /// A module or target to set instead of the global ceiling: `access`, `orbweb::pool`.
    target: Option<String>,
}

/// `GET /log/level` — what the error log threshold is right now, globally and per target.
async fn get_log_level() -> Response {
    Json(crate::logger::report()).into_response()
}

/// `PUT /log/level` `{"level": "debug", "target": "orbweb::pool"}` — move the error log's threshold
/// on a running process.
///
/// The change is not written to the configuration and does not survive a restart: turning debug on
/// is a debugging act, and a process that came back up at debug on its own would be surprising in a
/// different way. `RUST_LOG` stays the start-up answer, and the access log's own file settings are
/// configuration — those go through `PUT /config`.
async fn put_log_level(Json(body): Json<LogLevelBody>) -> Response {
    let level = match crate::logger::parse_level(&body.level) {
        Ok(level) => level,
        Err(e) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!("{e}; use one of {}", crate::logger::LEVEL_NAMES.join(", ")),
            );
        }
    };
    crate::logger::set(level, body.target.as_deref());
    // Error level, so the line survives whichever way the threshold just moved: without it the log
    // cannot explain why a stretch of it is empty.
    let level = crate::logger::name(level);
    match &body.target {
        Some(target) => log::error!("log level for {target} set to {level} over the Admin API"),
        None => log::error!("log level set to {level} over the Admin API"),
    }
    Json(crate::logger::report()).into_response()
}

#[derive(Deserialize)]
struct IssueBody {
    site: String,
    #[serde(default)]
    force: bool,
}

/// `POST /certs/issue` `{"site": "www", "force": false}` — order a site's first certificate, or
/// order another one before the current one is due.
///
/// The first issuance is an act, not a background job: the name has to point at this machine before
/// any CA will validate it, and an order every minute against a CA that counts orders per week is
/// worse than none. Renewals after the first are automatic — this endpoint is how a site gets its
/// first certificate, and `force` is how a key or a SAN list gets replaced today instead of in
/// thirty days.
async fn issue_cert(State(state): State<Arc<AdminState>>, Json(body): Json<IssueBody>) -> Response {
    let Some(acme) = &state.acme else {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "server.auto_tls is not configured, so there is no CA to order from",
        );
    };
    match acme.issue_now(&body.site, body.force).await {
        Ok(summary) => Json(summary).into_response(),
        Err(e) => {
            let status = match &e {
                crate::acme::IssueError::NotPlanned(_) => StatusCode::NOT_FOUND,
                crate::acme::IssueError::NotDue(_) | crate::acme::IssueError::Running(_) => {
                    StatusCode::CONFLICT
                }
                crate::acme::IssueError::Failed(_) => StatusCode::BAD_GATEWAY,
            };
            err(status, &e.to_string())
        }
    }
}

#[derive(Deserialize)]
struct PurgeBody {
    url: Option<String>,
    prefix: Option<String>,
    site: Option<String>,
}

/// `POST /cache/purge` `{"url": "https://one.test/logo.png"}`,
/// `{"prefix": "https://one.test/img/"}` or `{"site": "one"}` — drop stored responses without
/// waiting for them to expire, which is the whole point of deploying a new version of an asset.
///
/// `url` and `prefix` are the key text the store kept (`scheme://host/path?query`, the same string
/// [`crate::proxy::Orbweb::cache_key_callback`] makes), because the store keys on its hash and a
/// hash cannot be asked "what did you store under `/img/`?".
///
/// `site` asks the routing table instead: every stored host that would be handed to that site goes
/// with it. That covers the two things a name list cannot spell — a site whose `server_names` is
/// `*.example.com`, and a listener's `default_site`, which answers every host nobody claimed.
///
/// Nothing is refused here that the store would not accept: a target that matches nothing purges
/// zero entries and says so.
async fn purge_cache(
    State(state): State<Arc<AdminState>>,
    Json(body): Json<PurgeBody>,
) -> Response {
    let Some(store) = crate::cache::handle() else {
        return err(
            StatusCode::CONFLICT,
            "the response cache is off: `server.cache.max_bytes` is 0, so nothing is stored",
        );
    };
    // A target that cannot be a key would report "purged 0" for a request that was simply wrong.
    let key_text = |target: &str| target.starts_with("http://") || target.starts_with("https://");
    let (matcher, what) = match (body.url, body.prefix, body.site) {
        (Some(url), None, None) => {
            if !key_text(&url) {
                return err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    &format!(
                        "`{url}` has to start with `http://` or `https://`: a cache key is built \
                         from the scheme, host and path of the request that stored it"
                    ),
                );
            }
            let what = format!("url `{url}`");
            (
                Box::new(move |stored: &str| stored == url) as Box<dyn Fn(&str) -> bool>,
                what,
            )
        }
        (None, Some(prefix), None) => {
            if !key_text(&prefix) {
                return err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    &format!(
                        "`{prefix}` has to start with `http://` or `https://`: a cache key is \
                         built from the scheme, host and path of the request that stored it"
                    ),
                );
            }
            let what = format!("prefix `{prefix}`");
            (
                Box::new(move |stored: &str| stored.starts_with(prefix.as_str()))
                    as Box<dyn Fn(&str) -> bool>,
                what,
            )
        }
        (None, None, Some(site)) => {
            let tables = state.applier.tables().to_vec();
            if !tables
                .iter()
                .any(|t| t.load().sites().iter().any(|s| *s.name == site))
            {
                return err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    &format!(
                        "no site named `{site}` is being served: `GET /status` lists the names \
                         this process answers for"
                    ),
                );
            }
            let what = format!("site `{site}`");
            let matcher = move |stored: &str| match crate::cache::url_host(stored) {
                // A key whose host the tables cannot place belongs to no site.
                Some(host) => tables
                    .iter()
                    .any(|t| t.load().find(host).is_some_and(|s| *s.name == site)),
                None => false,
            };
            (Box::new(matcher) as Box<dyn Fn(&str) -> bool>, what)
        }
        _ => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "give exactly one of `url` (one key), `prefix` (a subtree) or `site` (every host \
                 that site answers), e.g. `{\"url\":\"https://one.test/logo.png\"}`",
            );
        }
    };
    let (count, freed) = store.purge_matching(matcher);
    log::info!(
        "admin POST /cache/purge {what}: {count} entr{} purged, {freed} bytes freed",
        if count == 1 { "y" } else { "ies" }
    );
    Json(json!({
        "ok": true,
        "purged": count,
        "bytes_freed": freed,
        "entries_left": store.entry_count(),
        "bytes_held": store.bytes_held(),
    }))
    .into_response()
}

/// Find the file that defines `name`, and where in it the entry to replace is.
///
/// Membership is decided by parsing the file, not by matching text: a `name:` that appears inside
/// some other entry's body must not be mistaken for the definition. The locator's own error is
/// then worth reporting — it explains what is wrong with the file the entry really lives in.
fn locate<S>(
    state: &Arc<AdminState>,
    what: &str,
    name: &str,
    holds: impl Fn(&str, &str) -> bool,
    span_of: impl Fn(&str, &str) -> Result<S, String>,
) -> Result<Option<(std::path::PathBuf, String, S)>, Response> {
    let mut found: Option<(std::path::PathBuf, String, S)> = None;
    for file in state.applier.files() {
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(e) => {
                return Err(err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("{}: {e}", file.display()),
                ));
            }
        };
        if !holds(&text, name) {
            continue;
        }
        let span = match span_of(&text, name) {
            Ok(span) => span,
            Err(e) => return Err(err(StatusCode::UNPROCESSABLE_ENTITY, &e)),
        };
        if found.is_some() {
            return Err(err(
                StatusCode::CONFLICT,
                &format!(
                    "{what} `{name}` is defined in more than one of the files the running \
                     configuration reads; edit it in the file directly"
                ),
            ));
        }
        found = Some((file, text, span));
    }
    Ok(found)
}

/// `404` with the files that were searched, because "no such site" and "the running configuration
/// reads a different directory than you think" look the same otherwise.
fn not_found(state: &Arc<AdminState>, what: &str, name: &str) -> Response {
    err(
        StatusCode::NOT_FOUND,
        &format!(
            "no {what} named `{name}` in the files the running configuration reads ({})",
            state
                .applier
                .files()
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )
}

/// Does this file's own YAML define `name` directly under the top-level `section`?
fn defines_key(text: &str, name: &str, section: &str) -> bool {
    serde_yaml_ng::from_str::<Yaml>(text)
        .ok()
        .and_then(|doc| {
            doc.get(section)
                .and_then(|entries| entries.get(name))
                .map(|_| ())
        })
        .is_some()
}

/// Does this file's own `sites:` list carry an entry named `name`?
fn defines_site(text: &str, name: &str) -> bool {
    serde_yaml_ng::from_str::<Yaml>(text)
        .ok()
        .and_then(|doc| {
            doc.get("sites").and_then(Yaml::as_sequence).map(|items| {
                items
                    .iter()
                    .any(|item| item.get("name").and_then(Yaml::as_str) == Some(name))
            })
        })
        .unwrap_or(false)
}

/// Which file an entry came from; `GET /sites/{name}` answers with it so a `PUT` can be checked
/// against the file the operator expected.
const HEADER_FILE: HeaderName = HeaderName::from_static("x-orbweb-file");

/// Apply a change to one of the configuration's own files, which is the entry file or a fragment
/// it includes, and turn the outcome into a response.
fn apply_edit(
    state: &Arc<AdminState>,
    path: &std::path::Path,
    text: &str,
    what: &str,
    actor: &str,
) -> Response {
    match state.applier.apply_file_edit(path, text, actor) {
        Ok(applied) => {
            log::info!(
                "admin {what}: configuration {version} applied by `{actor}`",
                version = applied.version
            );
            accepted(applied.version, applied.sites_before, applied.sites_after)
        }
        Err(EditError::Io(message)) => err(StatusCode::INTERNAL_SERVER_ERROR, &message),
        Err(EditError::NoChange(message)) => Json(json!({
            "ok": true,
            "unchanged": true,
            "version": state.applier.version(),
            "note": message,
        }))
        .into_response(),
        Err(EditError::Refused { reject, restored }) => {
            let status = match reject {
                Reject::Structural(_) => StatusCode::CONFLICT,
                Reject::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            };
            let mut message = reject.message();
            if !restored {
                message.push_str(&format!(
                    "; {} could not be written back and now holds the refused text, \
                     fix it by hand or PUT /config",
                    path.display()
                ));
            }
            log::warn!("admin {what} refused: {message}");
            err(status, &message)
        }
    }
}

/// `POST /reload` — re-read the entry file, i.e. the same thing `SIGHUP` does.
async fn reload(State(state): State<Arc<AdminState>>, headers: HeaderMap) -> Response {
    apply(&state, Source::File, "POST /reload", &actor(&headers))
}

/// `GET /config/history` — the versions `POST /config/rollback` would accept.
async fn history(State(state): State<Arc<AdminState>>) -> Response {
    Json(json!({
        "current": state.applier.version(),
        "available": state.applier.history(),
    }))
    .into_response()
}

/// `POST /config/rollback` `{"version": 3}` — write a held configuration back and apply it.
async fn rollback(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Json(body): Json<RollbackBody>,
) -> Response {
    let Some(text) = state.applier.historic_text(body.version) else {
        return err(
            StatusCode::NOT_FOUND,
            &format!(
                "version {} is not held in memory; available: {:?}",
                body.version,
                state.applier.history()
            ),
        );
    };
    apply(
        &state,
        Source::Text(&text),
        &format!("POST /config/rollback to {}", body.version),
        &actor(&headers),
    )
}

#[cfg(test)]
mod tests {
    use super::{bind_waiting, forwarded_client, matches_token};
    use ipnet::IpNet;
    use std::time::Duration;

    #[tokio::test]
    async fn a_port_held_by_the_retired_process_is_taken_when_it_lets_go() {
        // The shape of a binary upgrade: the old process still holds the management port while it
        // drains, and lets go a moment later.
        let holder = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let listen = holder.local_addr().expect("addr").to_string();
        let (_tx, mut rx) = tokio::sync::watch::channel(false);
        let releasing = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(holder);
        });
        let bound = bind_waiting(&listen, Duration::from_secs(5), &mut rx)
            .await
            .expect("the port comes free while we wait");
        assert!(
            bound.local_addr().is_ok(),
            "the wait should end in a listener"
        );
        releasing.await.expect("the holder let go");
    }

    #[tokio::test]
    async fn a_port_nobody_frees_is_given_up_on() {
        let holder = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let listen = holder.local_addr().expect("addr").to_string();
        let (_tx, mut rx) = tokio::sync::watch::channel(false);
        assert!(
            bind_waiting(&listen, Duration::from_millis(200), &mut rx)
                .await
                .is_none(),
            "something that is not going anywhere must not hold the service forever"
        );
    }

    #[tokio::test]
    async fn being_stopped_while_waiting_ends_the_wait() {
        let holder = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let listen = holder.local_addr().expect("addr").to_string();
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = tx.send(true);
        });
        assert!(
            bind_waiting(&listen, Duration::from_secs(30), &mut rx)
                .await
                .is_none(),
            "a shutdown is not a reason to keep waiting for a port"
        );
    }

    #[test]
    fn bearer_token_must_match_exactly() {
        assert!(matches_token("Bearer secret", "secret"));
        assert!(!matches_token("Bearer secret", "secret2"));
        assert!(!matches_token("Bearer ecret", "secret"));
        // The scheme is case sensitive, and a bare token is not accepted.
        assert!(!matches_token("bearer secret", "secret"));
        assert!(!matches_token("secret", "secret"));
        assert!(!matches_token("Basic secret", "secret"));
    }

    fn nets(entries: &[&str]) -> Vec<IpNet> {
        entries
            .iter()
            .flat_map(|entry| crate::access::parse_networks(entry).unwrap())
            .collect()
    }

    fn ips(entries: &[&str]) -> Vec<std::net::IpAddr> {
        entries.iter().map(|e| e.parse().unwrap()).collect()
    }

    /// The front's own address is not the client: the browser behind it is, which is the whole
    /// reason the setting exists -- otherwise one person mistyping a token throttles everyone
    /// arriving through the same proxy.
    #[test]
    fn a_trusted_front_names_the_client() {
        let trusted = nets(&["127.0.0.0/8"]);
        let peer: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(
            forwarded_client(&ips(&["203.0.113.9"]), &trusted, peer),
            "203.0.113.9".parse::<std::net::IpAddr>().unwrap()
        );
        // The rightmost untrusted hop: the front appended itself (or a second proxy did), and
        // anything to the left of an untrusted address is a claim nobody verified.
        assert_eq!(
            forwarded_client(
                &ips(&["198.51.100.7", "203.0.113.9", "127.0.0.1"]),
                &trusted,
                peer
            ),
            "203.0.113.9".parse::<std::net::IpAddr>().unwrap()
        );
    }

    /// A chain made only of addresses this API already trusts says nothing about who the client
    /// is, so the answer is the peer it arrived from rather than the leftmost claim.
    #[test]
    fn a_chain_of_trusted_hops_names_nobody() {
        let trusted = nets(&["127.0.0.0/8", "10.0.0.0/8"]);
        let peer: std::net::IpAddr = "10.0.0.5".parse().unwrap();
        for chain in [Vec::new(), ips(&["10.0.0.9", "127.0.0.1"])] {
            assert_eq!(forwarded_client(&chain, &trusted, peer), peer);
        }
    }
}

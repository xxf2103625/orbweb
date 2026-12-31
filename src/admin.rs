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
use axum::extract::{Extension, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use ipnet::IpNet;
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;
use serde::Deserialize;
use serde_json::json;
use serde_yaml_ng::Value as Yaml;
use std::convert::Infallible;
use std::os::unix::io::{FromRawFd, RawFd};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::broadcast;
use tokio_stream::wrappers::ReceiverStream;

use crate::account;
use crate::acme::{Acme, IssueError};
use crate::config::{AdminConfig, Config, ServerEntry};
use crate::configdocs;
use crate::edit;
use crate::limits::Limiters;
use crate::live;
use crate::metrics;
use crate::pool::Pools;
use crate::reload::{Applier, ConfigSnapshot, EditError, IfMatch, Reject, Source};
use crate::session::Sessions;
use crate::tls::CertStore;

/// The authenticated principal, injected by middleware after removing any client-supplied value.
const ACTOR_HEADER: &str = "x-orbweb-actor";

#[derive(Clone)]
struct DeclaredActor(String);

/// `X-Orbweb-Stage: 1` on `PUT /config`: write the entry file even when the change cannot be
/// applied without `--upgrade`, instead of answering `409` and touching nothing. The Web UI's
/// 「新建后端」 is the caller that needs it -- a new `upstreams:` entry is a new service, so no
/// reload can bring it up, and a page that gets `409` has no way to create one at all.
const STAGE_HEADER: &str = "x-orbweb-stage";

/// Whether this write asked to stage. Anything that is not `1`/`true` means no: the default
/// contract (「写进去的就已经生效」) is what every other caller gets.
fn wants_stage(headers: &HeaderMap) -> bool {
    headers
        .get(STAGE_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| matches!(value.trim(), "1" | "true"))
}

/// `X-Orbweb-Note: <encodeURIComponent(text)>` on a write: why the operator made this change. The
/// page encodes it because a header value cannot carry a newline and can barely carry Chinese, and
/// the reason for the whole header is that a configuration line says *what* changed and never why.
/// The note goes into the audit row and the error log, and never into the entry file: `GET /config`,
/// a diff of the configuration and the last-good snapshot stay byte-for-byte what the operator's own
/// editor would have written. The four writes that change running state instead of the configuration
/// (`POST /cache/purge`, `PUT /log/level`, `POST /certs/issue`, `PUT /account`) have no audit row to
/// put it in, so there it is the error log or nothing.
const NOTE_HEADER: &str = "x-orbweb-note";

/// How long a note may get, counted in characters. A log line that needs three terminal widths to
/// read explains nothing; 200 is longer than any sentence worth quoting at 3am and is what the
/// page's field allows.
const NOTE_MAX_CHARS: usize = 200;

/// Why a write happened: the cleaned `X-Orbweb-Note` text, which goes into the audit row and onto
/// the end of the write's log line.
struct Note(Option<String>);

impl Note {
    /// The cleaned text, which is what the audit row stores; `None` when the caller sent nothing
    /// worth logging.
    fn text(&self) -> Option<&str> {
        self.0.as_deref()
    }

    /// The tail for a log line a handler writes itself: see [`note_tail`].
    fn tail(&self) -> String {
        note_tail(self.text())
    }
}

/// The tail a note adds to a log line: ` note="…"` with one space in front, or nothing at all — a
/// write that sent no note has to log the exact sentence it logged before this header existed, so
/// the greps people already run keep working.
fn note_tail(note: Option<&str>) -> String {
    match note {
        Some(text) => format!(" note=\"{text}\""),
        None => String::new(),
    }
}

impl<S> FromRequestParts<S> for Note
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Infallible> {
        let note = parts
            .headers
            .get(NOTE_HEADER)
            .and_then(|value| note_text(value.as_bytes()));
        let declared = parts
            .extensions
            .get::<DeclaredActor>()
            .map(|actor| actor.0.as_str());
        Ok(Note(match (note, declared) {
            (Some(note), Some(actor)) => Some(format!("{note} [declared actor: {actor}]")),
            (None, Some(actor)) => Some(format!("declared actor: {actor}")),
            (note, None) => note,
        }))
    }
}

/// Percent-decode a note, flatten it onto one line, and cut it to [`NOTE_MAX_CHARS`] characters.
///
/// Decoding is lossy rather than rejected because the header is a courtesy, not a contract the
/// caller can fail: a CLI that sends the text raw (`curl -H 'X-Orbweb-Note: 轮换密钥'`) gets its note
/// logged too. Newlines become spaces rather than being stripped — `note="a\nb"` glued into one
/// line would otherwise forge a second audit entry, which is the one thing a free-text field in a
/// log line must not be able to do. Truncation counts characters, so a note cut at the limit
/// cannot end in half a UTF-8 sequence.
fn note_text(raw: &[u8]) -> Option<String> {
    let decoded = percent_encoding::percent_decode(raw).decode_utf8_lossy();
    let flat: String = decoded
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect();
    let text = flat.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.chars().take(NOTE_MAX_CHARS).collect())
}

/// The cookie `POST /login` sets: `HttpOnly`, so a script that got injected into the page cannot
/// read out the value that *is* the credential.
const SESSION_COOKIE: &str = "orbweb_session";
/// Its companion, deliberately readable: every mutation has to send this value back in a header,
/// which a request a third-party page managed to make cannot do.
const CSRF_COOKIE: &str = "orbweb_csrf";
const CSRF_HEADER: &str = "x-csrf-token";

/// An omitted ACL admits all peers; the default bind itself is loopback-only.
const DEFAULT_ALLOW: [&str; 2] = ["0.0.0.0/0", "::/0"];

struct AdminState {
    applier: Arc<Applier>,
    pools: Arc<Pools>,
    certs: Arc<CertStore>,
    /// Issuance state, `None` when `server.auto_tls` is off. `GET /certs` reports what is *missing*
    /// from here: a site whose order keeps failing has no certificate to list at all.
    acme: Option<Arc<Acme>>,
    /// The limiter tables, so a scrape can report how many keys they are tracking.
    limits: Arc<Limiters>,
    /// The one account's password: `server.admin.password` when written, otherwise what
    /// [`crate::account`] generated at start-up. Empty only when the machine had no randomness, and
    /// that refuses every request rather than answering unauthenticated.
    password: String,
    metrics_token: Option<String>,
    ready_upstreams: Vec<String>,
    /// The account this process answers to: `server.admin.account`, `orbweb` unless written. A label,
    /// not a credential -- the password above is the whole credential -- and it is fixed for the life
    /// of the process: renaming means editing the configuration and restarting, the same as the
    /// password, because `server.admin` is a structural block either way.
    account: String,
    /// Which half supplied the password -- the configuration or this process -- which is what the
    /// start-up line names, because "there is no password in the configuration" is a thing operators
    /// forget they set up.
    password_from: account::Origin,
    /// Source addresses the API answers to. Empty when the listener has no address to check
    /// (a unix socket), or when `allow` was written empty, which refuses everything.
    allow: Vec<IpNet>,
    /// `server.admin.real_ip_from`: proxies whose `X-Forwarded-For` may name the client. Only the
    /// login throttle, the log line and the cookie's `Secure` attribute follow it; `allow` above is
    /// the gate, and it reads the peer. Same compiler and same walk as the listener's
    /// `real_ip_from` ([`crate::access::RealIp`]), so one request cannot be two different clients
    /// depending on which table is asked.
    real_ip: crate::access::RealIp,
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
    /// A listening descriptor the supervisor (systemd's socket unit) opened for `listen` and
    /// handed over. `Some` means the port is already held by something outside this process, so
    /// binding it again would fail with `EADDRINUSE` against the very socket that was passed to us
    /// -- [`take_listener`] serves on the descriptor instead. Claimed by address in
    /// `crate::socket_activation::claim`, which is also what made it non-blocking.
    inherited_fd: Option<RawFd>,
}

impl AdminService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: &AdminConfig,
        applier: Arc<Applier>,
        pools: Arc<Pools>,
        certs: Arc<CertStore>,
        acme: Option<Arc<Acme>>,
        limits: Arc<Limiters>,
        bind_wait: Duration,
        inherited_fd: Option<RawFd>,
    ) -> Self {
        // One account, one password, both read out of the configuration. Resolved here -- once per
        // process, and `server.admin` is a structural key, so not on reload -- and the Chinese lines
        // are the operator's only sight of a password nobody wrote.
        let account = account::resolve(&cfg.account, cfg.password.as_deref());
        for line in &account.lines {
            println!("orbweb: {line}");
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
        // The same compiler the listener uses: unparseable entries are configuration errors, so
        // reaching here with one means the two paths disagree about what parses.
        let real_ip = crate::access::RealIp::compile(&cfg.real_ip_from)
            .expect("server.admin.real_ip_from was validated when the configuration was read");
        AdminService {
            listen: cfg.listen.clone(),
            bind_wait,
            inherited_fd,
            state: Arc::new(AdminState {
                applier,
                pools,
                certs,
                acme,
                limits,
                account: cfg.account.clone(),
                password: account.password,
                metrics_token: cfg.metrics_token.clone(),
                ready_upstreams: cfg.ready_upstreams.clone(),
                password_from: account.origin,
                allow,
                real_ip,
                socket: cfg.listen.starts_with("unix:"),
                ui: cfg.ui,
                sessions: Arc::new(Sessions::default()),
                started: Instant::now(),
            }),
        }
    }

    /// The credential half of the start-up line: which account answers, and that it has a password at
    /// all -- a process that could not generate one refuses everything, and the console has already
    /// said why.
    fn account_note(&self) -> String {
        if self.state.password.is_empty() {
            return format!(
                "account {} has no password, every request is refused",
                self.state.account
            );
        }
        let from = match &self.state.password_from {
            account::Origin::Config => "from server.admin.password".to_string(),
            account::Origin::Generated => {
                "generated for this process, not written down".to_string()
            }
            account::Origin::Ephemeral { reason } => {
                format!("generated, not written down ({reason})")
            }
        };
        format!(
            "account {}, bearer password required, password {from}",
            self.state.account
        )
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
        let Some(listener) = take_listener(
            &self.listen,
            self.inherited_fd,
            self.bind_wait,
            &mut shutdown,
        )
        .await
        else {
            // Logged by `bind_waiting`. A proxy that works beats an API that arrived late.
            return;
        };
        log::info!(
            "admin api on http://{} ({}; sources: {}; {})",
            self.listen,
            self.account_note(),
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
        let Some(listener) = bind_waiting_unix(&path, self.bind_wait, &mut shutdown).await else {
            return;
        };
        crate::reload::handover_phase("admin_api");
        // This API rewrites the configuration, so the socket is not another user's to talk to:
        // the file mode is the access control a unix listener has.
        if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            log::warn!("admin: cannot set permissions on {}: {e}", path.display());
        }
        log::info!(
            "admin api on unix:{} (0600; {})",
            path.display(),
            self.account_note()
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
        .route("/readyz/details", get(readiness_details))
        .route("/config", get(get_config).put(put_config))
        .route("/check", post(check))
        .route("/reload", post(reload))
        .route("/sites", get(list_sites))
        .route(
            "/sites/{name}",
            get(get_site).put(put_site).delete(delete_site),
        )
        .route("/sites/{name}/enabled", put(put_site_enabled))
        .route("/check/site", post(check_site))
        .route("/whoami", get(whoami))
        .route("/upstreams/{name}/servers", put(put_servers))
        .route("/cache/purge", post(purge_cache))
        .route("/certs", get(list_certs))
        .route("/certs/issue", post(issue_cert))
        .route("/log/level", get(get_log_level).put(put_log_level))
        // Both read the lines the process still holds in memory; `/logs/stream` keeps sending them
        // as they are written. A read, so whoever holds the password can watch a deploy.
        .route("/logs", get(logs))
        .route("/logs/stream", get(logs_stream))
        // 配置说明:`docs/17-config-guide.md`(怎么用)+ `docs/03-config-reference.md` 的字段表,
        // 编进二进制后交给页面渲染,所以页面上的字与仓库里那两份是同一份字节。读的是文档不是运行
        // 状态,但默认值与取值范围不值得对公网敞开,照样在口令后面。
        .route("/docs/config", get(config_docs))
        .route("/docs/config.md", get(config_docs_raw))
        .route("/docs/guide.md", get(config_guide_raw))
        // 完整实例:页面上列的那份代码块与 `conf/full-example.yaml` 是同一份字节。
        .route("/docs/config.example.yaml", get(config_example_raw))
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
            // Someone reaching a management port types the host and nothing else. The page lives
            // under `/ui/`, so the bare root points there instead of answering 404 at the one URL a
            // person is most likely to try first. 307 rather than 301: `ui: false` is one config line
            // away, and a cached permanent redirect would keep sending browsers to a page that is
            // gone. `ui: false` registers nothing here, so the root stays a 404 -- there is no page
            // to send anyone to.
            .route("/", get(|| async { Redirect::temporary("/ui/") }))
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
    // Whether the body arrives as `br`, `gzip` or verbatim depends on a request header, so
    // anything caching this response has to key on that header too.
    headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    headers
}

/// One thing this process can do to a response body, and how.
struct Coding {
    name: &'static str,
    encode: fn(&[u8]) -> Option<Vec<u8>>,
}

/// What the client said it can read, of the two codings the content sites also offer. Brotli
/// first because it is the smaller of the two for the same text; `identity`, a header that names
/// neither, and no header at all get the bytes as they are.
fn chosen_coding(accept: Option<&str>) -> Option<&'static Coding> {
    static CODINGS: [Coding; 2] = [
        Coding {
            name: "br",
            encode: brotli_bytes,
        },
        Coding {
            name: "gzip",
            encode: gzip_bytes,
        },
    ];
    let accept = accept?;
    CODINGS.iter().find(|coding| {
        accept.split(',').any(|entry| {
            let entry = entry.split(';').next().unwrap_or("").trim();
            entry == coding.name || entry == "*"
        })
    })
}

fn gzip_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    use flate2::{Compression, write::GzEncoder};
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    std::io::Write::write_all(&mut encoder, bytes).ok()?;
    encoder.finish().ok()
}

fn brotli_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        // Quality 5, the same trade the content path makes: this runs once per asset per process,
        // but it runs on the request that asks for it, so it is somebody's first paint.
        let mut encoder = brotli::CompressorWriter::new(&mut out, 4096, 5, 22);
        std::io::Write::write_all(&mut encoder, bytes).ok()?;
    }
    Some(out)
}

/// The embedded page used to go out verbatim, which for the 487 KB bundle a browser has to fetch
/// before it can paint anything is the one place where the management port is slower than it has
/// to be (measured: 486 875 B on the wire, 161 KB gzipped, and two requests over a mobile link
/// crossing the `access_log.slow` threshold on it). Content sites compress through pingora's
/// streaming compressor on the way out; this is axum, so the codings are produced here — once per
/// asset, then served from a cache. The hashed names under `assets/` cannot change under a running
/// process, so the pointer to the embedded bytes is a stable key, and `Bytes` shares the buffer
/// instead of copying it per request.
fn encoded(asset: &crate::ui::Asset, accept: Option<&str>) -> Option<(&'static str, bytes::Bytes)> {
    if !crate::staticfile::compressible(&asset.content_type, asset.bytes.len() as u64) {
        return None;
    }
    let coding = chosen_coding(accept)?;
    static CACHE: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<(usize, &'static str), bytes::Bytes>>,
    > = std::sync::LazyLock::new(Default::default);
    let cache = &CACHE;
    let key = (asset.bytes.as_ptr() as usize, coding.name);
    if let Some(bytes) = cache.lock().ok()?.get(&key) {
        return Some((coding.name, bytes.clone()));
    }
    let body = (coding.encode)(asset.bytes)?;
    let bytes = bytes::Bytes::from(body);
    // A poisoned lock only costs the cache, not the response: the bytes are still correct.
    if let Ok(mut cache) = cache.lock() {
        cache.insert(key, bytes.clone());
    }
    Some((coding.name, bytes))
}

fn serve_ui(path: &str, headers: &HeaderMap) -> Response {
    match crate::ui::lookup(path) {
        Some(asset) => {
            let mut response = asset_headers(&asset);
            let accept = headers
                .get(header::ACCEPT_ENCODING)
                .and_then(|value| value.to_str().ok());
            match encoded(&asset, accept) {
                Some((coding, body)) => {
                    response.insert(header::CONTENT_ENCODING, HeaderValue::from_static(coding));
                    (StatusCode::OK, response, body).into_response()
                }
                None => (StatusCode::OK, response, asset.bytes).into_response(),
            }
        }
        None => (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            crate::ui::MISSING,
        )
            .into_response(),
    }
}

async fn ui_shell(headers: HeaderMap) -> Response {
    serve_ui("", &headers)
}

async fn ui_asset(Path(path): Path<String>, headers: HeaderMap) -> Response {
    serve_ui(&path, &headers)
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

/// Instance readiness requires a serving site and only explicitly critical upstreams.
async fn readyz(State(state): State<Arc<AdminState>>) -> Response {
    let snapshot = state.applier.runtime_snapshot();
    let tables = snapshot.tables();
    if tables.is_empty() || tables.iter().all(|table| table.site_count() == 0) {
        return (StatusCode::SERVICE_UNAVAILABLE, "no site is serving\n").into_response();
    }
    let pools = snapshot.pools();
    let dead: Vec<&str> = state
        .ready_upstreams
        .iter()
        .filter(|name| {
            !pools.iter().any(|pool| {
                pool.name == **name
                    && pool
                        .backends
                        .iter()
                        .any(|backend| backend.healthy && !backend.marked_down)
            })
        })
        .map(String::as_str)
        .collect();
    if dead.is_empty() {
        (StatusCode::OK, "ready\n".to_string()).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "no healthy backend behind critical upstreams: {}\n",
                dead.join(", ")
            ),
        )
            .into_response()
    }
}

/// Authenticated per-site diagnostics do not change instance readiness.
async fn readiness_details(State(state): State<Arc<AdminState>>) -> Response {
    let snapshot = state.applier.runtime_snapshot();
    let pools = snapshot.pools();
    let mut sites = Vec::new();
    for (listener, table) in state.applier.tables().iter().zip(snapshot.tables()) {
        for site in table.sites() {
            let mut upstreams = Vec::new();
            for name in site
                .locations
                .iter()
                .filter_map(|location| location.upstream.as_deref())
            {
                if upstreams.iter().any(|(held, _)| *held == name) {
                    continue;
                }
                let healthy = pools.iter().any(|pool| {
                    pool.name == name
                        && pool
                            .backends
                            .iter()
                            .any(|backend| backend.healthy && !backend.marked_down)
                });
                upstreams.push((name, healthy));
            }
            sites.push(json!({
                "name": site.name.as_ref(),
                "listener": listener.listen_id(),
                "healthy": upstreams.iter().all(|(_, healthy)| *healthy),
                "upstreams": upstreams.iter().map(|(name, healthy)| json!({"name": name, "healthy": healthy})).collect::<Vec<_>>(),
            }));
        }
    }
    Json(json!({"sites": sites, "critical_upstreams": state.ready_upstreams})).into_response()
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
    /// A threshold over the system log's levels: `error`, `warn`, `info`, `debug` or `all`
    /// (`all` when nothing is said). It says nothing about the access log, whose lines have no
    /// level to rank — see [`log_level`].
    #[serde(default)]
    level: Option<String>,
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
fn log_kinds(wanted: Option<&str>) -> Result<&'static [&'static str], ApiError> {
    match wanted.unwrap_or(live::ACCESS) {
        live::ACCESS => Ok(&[live::ACCESS][..]),
        live::ERROR => Ok(&[live::ERROR][..]),
        "both" => Ok(&[live::ACCESS, live::ERROR][..]),
        other => Err(ApiError::Status(
            StatusCode::BAD_REQUEST,
            format!("`{other}` is not a log; `kind` is `access`, `error`, or `both`"),
        )),
    }
}

/// How loud a line has to be to pass a `?level=` threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    All,
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::All => "all",
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }

    /// The quietest rank this filter still answers with. `debug` and `all` share a floor because
    /// `TRACE` counts as `debug` here: dropping to the level the runtime can actually be set to
    /// (`PUT /log/level` stops at debug) is the useful end of the scale.
    fn floor(self) -> u8 {
        match self {
            Level::Error => 3,
            Level::Warn => 2,
            Level::Info => 1,
            Level::Debug | Level::All => 0,
        }
    }

    fn keeps(self, kind: &str, text: &str) -> bool {
        // Only the system log has a level. An access line carried by the logger arrives prefixed
        // `INFO access`, but that is the transport's prefix, not a claim about the request -- and
        // the same request's line reaches the ring with no prefix at all when the site's access log
        // has a `file`, because those bytes come back off the disk. A threshold that ranked the two
        // differently would filter by a config detail nobody asked about, so access lines pass.
        if self == Level::All || kind != live::ERROR {
            return true;
        }
        match line_level(text) {
            Some(rank) => rank >= self.floor(),
            // A filter may not hide a line it cannot rank: the odd real error — a wrapped
            // continuation, a line a dependency wrote to stderr itself — is exactly the thing
            // shaped unlike the noise it is being filtered out of.
            None => true,
        }
    }
}

/// Which levels a `level=` asks for, or the answer to give a value that names none.
fn log_level(wanted: Option<&str>) -> Result<Level, ApiError> {
    match wanted.unwrap_or("all") {
        "all" => Ok(Level::All),
        "debug" => Ok(Level::Debug),
        "info" => Ok(Level::Info),
        "warn" => Ok(Level::Warn),
        "error" => Ok(Level::Error),
        other => Err(ApiError::Status(
            StatusCode::BAD_REQUEST,
            format!(
                "`{other}` is not a level; `level` is `error`, `warn`, `info`, `debug`, or `all`"
            ),
        )),
    }
}

/// The rank of an error-log line, read from the shape the logger writes:
/// `[2026-12-29T03:18:11+08:00 ERROR pingora_proxy] …`. `None` for anything that does not start
/// that way — an access line, a continuation of a multi-line message, output from before the
/// logger took over.
fn line_level(text: &str) -> Option<u8> {
    let inside = text.strip_prefix('[')?.split_once(']')?.0;
    // Not at a fixed position: a line the logger wrote carries `[timestamp LEVEL target]`, while the
    // copies it re-logs -- the slow-request line -- carry `[LEVEL target]` and nothing else. An
    // access line's bracket holds only the timestamp, so it names no level and survives every
    // threshold, which is what a line without a level has to do.
    inside.split_whitespace().find_map(|token| match token {
        "ERROR" => Some(3),
        "WARN" => Some(2),
        "INFO" => Some(1),
        "DEBUG" | "TRACE" => Some(0),
        _ => None,
    })
}

fn line_json(line: &live::Line) -> serde_json::Value {
    json!({"seq": line.seq, "kind": line.kind, "text": line.text})
}

/// The event's name is the kind (`access` / `error`), so a client that asked for `both` knows which
/// log a line came from without guessing at the text — an access line is not always the
/// IP-address-prefixed shape (`access_log.format: json` starts one with `{`).
fn line_event(line: &live::Line) -> Event {
    Event::default()
        .event(line.kind)
        .id(format!("{}:{}", live::generation(), line.seq))
        .data(line.text.clone())
}

fn json_event(name: &str, body: &serde_json::Value) -> Event {
    Event::default()
        .event(name)
        .json_data(body)
        .expect("an object of strings and numbers always serialises")
}

/// Legacy, malformed, future and other-process cursors must restart from the available ring.
fn stream_cursor(value: Option<&str>, generation: &str, current: u64) -> (Option<u64>, bool) {
    let cursor = value.map(str::trim).filter(|value| !value.is_empty());
    let after = cursor
        .and_then(|id| {
            let (held, seq) = id.split_once(':')?;
            (held == generation)
                .then(|| seq.parse::<u64>().ok())
                .flatten()
        })
        .filter(|seq| *seq <= current);
    (after, cursor.is_some() && after.is_none())
}

/// The newest `want` lines **of each kind** in `read` that pass `level`, oldest first.
///
/// Two rules, both learned the hard way:
///
/// Filter first, trim second -- `tail=200` promises 200 lines of what was asked for, not whatever
/// few of the newest 200 happened to survive the filter. The stream used to trim before filtering,
/// which opened the log page on "WARN and up" with two lines out of a ring holding dozens, silently
/// (`dropped` was 0, so not even a `gap` said the answer had been cut short).
///
/// And `want` counts *per kind*: `kind=both&tail=5` asks for five of each, so a busy error log must
/// not answer with five error lines and no access line at all. `logs` reads one kind at a time,
/// where the two rules are the same thing; the stream merges both kinds under one atomic snapshot,
/// where they are not.
fn kept_lines(read: Vec<Arc<live::Line>>, level: Level, want: usize) -> Vec<Arc<live::Line>> {
    let kept: Vec<_> = read
        .into_iter()
        .filter(|line| level.keeps(line.kind, &line.text))
        .collect();
    // Walk back from the newest, keeping the first `want` seen of each kind.
    let mut seen: Vec<(&'static str, usize)> = Vec::new();
    let mut out: Vec<Arc<live::Line>> = Vec::with_capacity(kept.len());
    for line in kept.into_iter().rev() {
        let held = match seen.iter_mut().find(|(kind, _)| *kind == line.kind) {
            Some(entry) => entry,
            None => {
                seen.push((line.kind, 0));
                seen.last_mut().unwrap()
            }
        };
        if held.1 < want {
            held.1 += 1;
            out.push(line);
        }
    }
    out.reverse();
    out
}

/// `GET /logs` — the newest lines this process still holds, oldest first.
///
/// The file is the history; this is what the process remembers, which is also the only answer
/// there is for an access log with no `file` and for the error log (both go to stderr). Lines
/// written before this process started, or by the process a `--upgrade` replaced, are not here —
/// `docs/07-admin-api.md` says how big the ring is.
async fn logs(Query(query): Query<LogQuery>) -> Result<Response, ApiError> {
    let kinds = log_kinds(query.kind.as_deref())?;
    let level = log_level(query.level.as_deref())?;
    let want = query.tail.unwrap_or(100).clamp(1, live::CAPACITY);
    let mut lines = Vec::new();
    for kind in kinds {
        // A threshold means reading the whole ring, not the tail the client asked for; see
        // [`kept_lines`] for why the order matters.
        let read = if level == Level::All {
            live::tail(kind, want)
        } else {
            live::tail(kind, live::CAPACITY)
        };
        lines.extend(kept_lines(read, level, want));
    }
    lines.sort_by_key(|line| line.seq);
    let body = json!({
        "kinds": kinds,
        "level": level.name(),
        "capacity": live::CAPACITY,
        "held": {
            "access": live::held(live::ACCESS),
            "error": live::held(live::ERROR),
        },
        "lines": lines.iter().map(|line| line_json(line)).collect::<Vec<_>>(),
    });
    Ok(Json(body).into_response())
}

/// `GET /logs/stream` — the same lines, pushed as server-sent events.
///
/// Three things make it usable rather than merely live: it starts from the tail instead of from
/// now, `Last-Event-ID` resumes from the sequence the client stopped at, and a client that falls
/// behind is told how many lines it missed instead of quietly reading a log with holes in it.
/// The fan-out is lossy on purpose — nobody watching a log gets to slow one down.
async fn logs_stream(
    headers: HeaderMap,
    Query(query): Query<LogQuery>,
) -> Result<Response, ApiError> {
    let kinds = log_kinds(query.kind.as_deref())?;
    let level = log_level(query.level.as_deref())?;
    let want = query.tail.unwrap_or(100).clamp(1, live::CAPACITY);
    let follow = !switched_off(query.follow.as_deref());
    // Legacy numeric IDs carry no generation and cannot safely be resumed after a restart.
    let (after, reset) = stream_cursor(
        headers
            .get("last-event-id")
            .and_then(|value| value.to_str().ok()),
        live::generation(),
        live::current_sequence(),
    );
    // Subscribe before one atomic multi-kind snapshot so the replay/live seam cannot lose lines.
    let mut receiver = live::subscribe();
    // A threshold widens the read exactly like `logs` reads it: filtering the newest `want` lines is
    // not "the newest `want` lines above the threshold". Reading only `want` here would open the log
    // page on "WARN and up" and show three lines because the newest 200 happened to hold three, with
    // `dropped` at 0 so not even a `gap` says the answer was cut short.
    let replay_want = if reset || level != Level::All {
        live::CAPACITY
    } else {
        want
    };
    let snapshot = live::snapshot(kinds, after, replay_want);
    let replay = snapshot.lines;
    let dropped = snapshot.dropped;
    let (sender, body) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
    let hello = json!({
        "kinds": kinds,
        "level": level.name(),
        "capacity": live::CAPACITY,
        "held": {
            "access": live::held(live::ACCESS),
            "error": live::held(live::ERROR),
        },
        "follow": follow,
        "resumed": after.is_some(),
        "generation": live::generation(),
    });
    tokio::spawn(async move {
        // The client hanging up closes the receiver, and every `send` below then fails: that is
        // how this task learns the browser is gone, without a watch channel for it.
        let mut last = after.unwrap_or(0);
        if sender.send(Ok(json_event("hello", &hello))).await.is_err() {
            return;
        }
        if reset {
            let gap = json!({"reason": "generation", "dropped": 0});
            let event = json_event("gap", &gap).id(format!("{}:0", live::generation()));
            if sender.send(Ok(event)).await.is_err() {
                return;
            }
        } else if dropped > 0 {
            let gap = json!({"reason": "overflow", "dropped": dropped, "since": after});
            if sender.send(Ok(json_event("gap", &gap))).await.is_err() {
                return;
            }
        }
        for line in kept_lines(replay, level, want) {
            if line.seq <= last {
                continue;
            }
            // The cursor advances over filtered lines too: the client's `Last-Event-ID` is a
            // sequence, and a replay that skipped over 200 INFO lines still read 200 lines.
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
                    if !level.keeps(line.kind, &line.text) {
                        continue;
                    }
                    if sender.send(Ok(line_event(&line))).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(lost)) => {
                    let gap = json!({"reason": "overflow", "dropped": lost, "since": last});
                    if sender.send(Ok(json_event("gap", &gap))).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    Ok(axum::response::sse::Sse::new(ReceiverStream::new(body))
        // A comment every 15s: a browser cannot tell a dead stream from a quiet one, and neither
        // can anything in between that decides an idle connection may go.
        .keep_alive(
            KeepAlive::new()
                .interval(std::time::Duration::from_secs(15))
                .text("ping"),
        )
        .into_response())
}

/// `{"error": "..."}` with a status: [`ApiError::Status`] spelled as a value, for the middleware and
/// the handlers that answer directly instead of through a `Result`.
fn err(status: StatusCode, message: &str) -> Response {
    ApiError::Status(status, message.to_string()).into_response()
}

/// Every failure the API answers with, and the only place a failure's status is decided.
///
/// The `Applier`'s two error types and ACME's one used to be matched wherever a handler happened to
/// stand, which is how one `Reject` came to be mapped to `409`/`422` in two copies free to drift
/// apart. A new failure now has exactly one `match` to be taught.
enum ApiError {
    /// The caller proved nothing. Not JSON: a line of text with `WWW-Authenticate: Bearer` is what
    /// a curl without a token has always gotten, and an expired browser cookie gets the same --
    /// with a sentence that names both kinds of credential, not the bearer one alone.
    Unauthorized,
    /// A configuration the `Applier` refused, so the running one is untouched: something outside
    /// `sites:` moved, which no reload can apply (`409`), or the text does not parse or validate,
    /// which the caller can fix (`422`).
    Reject(Reject),
    /// A file the API had to read or write and could not: the entry file, a fragment, or the probe
    /// a validation writes next to the entry. Nothing moved, so this is a disk or permissions
    /// problem rather than a bad configuration.
    Io(String),
    /// A refused edit of one of the configuration's own files, and whether the previous text could
    /// be put back. When it could not, the file is left holding the refused text -- a mess the
    /// operator has to be told about by name, not one the message walks past.
    Refused {
        path: PathBuf,
        reject: Reject,
        restored: bool,
    },
    /// An issuance the ACME state refused: no site asking (`404`), nothing due or one already
    /// running (`409`), or the CA said no (`502`).
    Issue(IssueError),
    /// Validation that came back as a list rather than a sentence. `POST /check` and
    /// `POST /check/site` answer with the list itself instead of the `{"error": …}` shape, because a
    /// broken configuration has more than one problem and fixing it in one pass needs all of them.
    Errors(Vec<String>),
    /// Anything else, with the status it is answered with.
    Status(StatusCode, String),
}

/// What a caller that proved nothing is told. Both credentials are named: a browser's is a session
/// cookie and a curl's is a bearer header, and a sentence about bearer tokens alone sent cookie
/// callers looking for a header they had never been asked to send.
const UNAUTHORIZED: &str = "missing or wrong credentials: send \"Authorization: Bearer <password>\", \
                            or POST /login for a session cookie";

impl ApiError {
    /// The sentence the caller reads -- which is also what a refused change is logged as, so the
    /// response and the log line cannot tell two different stories about one refusal.
    fn message(&self) -> String {
        match self {
            ApiError::Unauthorized => UNAUTHORIZED.to_string(),
            ApiError::Reject(reject) => reject.message(),
            ApiError::Io(message) | ApiError::Status(_, message) => message.clone(),
            ApiError::Refused {
                path,
                reject,
                restored,
            } => {
                let mut message = reject.message();
                if !restored {
                    message.push_str(&format!(
                        "; {} could not be written back and now holds the refused text, \
                         fix it by hand or PUT /config",
                        path.display()
                    ));
                }
                message
            }
            ApiError::Issue(e) => e.to_string(),
            ApiError::Errors(errors) => errors.join("; "),
        }
    }

    /// The status this failure is answered with.
    fn status(&self) -> StatusCode {
        match self {
            ApiError::Unauthorized => StatusCode::UNAUTHORIZED,
            // A refused edit and a refused whole configuration are the same refusal; only the
            // message differs, and that is `message()`'s business.
            ApiError::Reject(reject) | ApiError::Refused { reject, .. } => match reject {
                Reject::Structural(_) => StatusCode::CONFLICT,
                Reject::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
                Reject::Stale { .. } => StatusCode::PRECONDITION_FAILED,
            },
            ApiError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
            ApiError::Issue(e) => match e {
                IssueError::NotPlanned(_) => StatusCode::NOT_FOUND,
                IssueError::NotDue(_) | IssueError::Running(_) => StatusCode::CONFLICT,
                IssueError::Failed(_) => StatusCode::BAD_GATEWAY,
            },
            ApiError::Errors(_) => StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::Status(status, _) => *status,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            // `WWW-Authenticate: Bearer` is a lie to a browser whose cookie just expired, but it is
            // the same lie the API has always told, and nothing keys off it. The body is the shared
            // sentence rather than a second copy, so the two cannot drift apart.
            ApiError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
                format!("{UNAUTHORIZED}\n"),
            )
                .into_response(),
            ApiError::Errors(errors) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "ok": false, "errors": errors })),
            )
                .into_response(),
            // The `{"error": …}` shape, spelled out rather than through `err()`: `err()` builds an
            // `ApiError::Status` and asks *this* function for the response.
            other => (other.status(), Json(json!({ "error": other.message() }))).into_response(),
        }
    }
}

/// The listener to serve the API on: the descriptor the supervisor handed over, or one we bind
/// ourselves -- waiting out the drain window of whatever still holds the port.
///
/// The two are mutually exclusive by construction. With socket activation the socket unit holds
/// `listen` for the whole life of the unit, so a bind of our own would never succeed; without it,
/// nobody hands anything over and the wait is what carries us across a binary upgrade.
async fn take_listener(
    listen: &str,
    inherited_fd: Option<RawFd>,
    bind_wait: Duration,
    shutdown: &mut ShutdownWatch,
) -> Option<TcpListener> {
    match inherited_fd {
        // `crate::socket_activation::claim` matched this descriptor's own address against
        // `server.admin.listen`, and `collect()` set `O_NONBLOCK` -- a supervisor's descriptor
        // arrives blocking, and tokio would park in `accept` forever without it.
        Some(fd) => {
            // tokio only wants the descriptor wrapped, and only accepts a non-blocking one --
            // which `collect()` already guaranteed. A failure here is a descriptor that is not a
            // socket at all; binding would then fail against it too, so say so and stop.
            let std = unsafe { std::net::TcpListener::from_raw_fd(fd) };
            match TcpListener::from_std(std) {
                Ok(listener) => {
                    log::info!(
                        "admin api reuses the listening socket held by the supervisor (fd {fd})"
                    );
                    Some(listener)
                }
                Err(e) => {
                    log::error!(
                        "admin api: the socket handed over (fd {fd}) is not usable ({e}); \
                         the management API stays off"
                    );
                    None
                }
            }
        }
        None => bind_waiting(listen, bind_wait, shutdown).await,
    }
}

/// Bind the management port, allowing a previous process time to release it.
/// A transient bind conflict must not silently leave a running proxy without its management API:
/// `listen` is likely to be held for a while by the process being retired, so retry instead of
/// giving up on the first `EADDRINUSE`.
async fn bind_waiting(
    listen: &str,
    wait: Duration,
    shutdown: &mut ShutdownWatch,
) -> Option<TcpListener> {
    let deadline = tokio::time::Instant::now() + wait;
    let mut waiting = false;
    loop {
        match TcpListener::bind(listen).await {
            Ok(listener) => {
                crate::reload::handover_phase("admin_api");
                return Some(listener);
            }
            Err(e) => {
                if tokio::time::Instant::now() >= deadline {
                    // A management port we cannot bind must not take the proxy down with it.
                    log::error!("admin: cannot bind {listen}: {e}");
                    return None;
                }
                if !waiting {
                    // Once, not on every attempt.
                    log::warn!(
                        "admin: {listen} is still held ({}); waiting up to {}s for its owner to release it",
                        e,
                        wait.as_secs()
                    );
                    waiting = true;
                }
                tokio::select! {
                    // Retry promptly when the previous owner releases the port.
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                    // Stopped before the port came free: there is nothing to serve.
                    _ = shutdown.changed() => return None,
                }
            }
        }
    }
}

/// Bind the management socket, waiting for a previous owner or removing a stale socket after a
/// crash. A name that exists makes `bind()` fail whether or not anyone is listening on it.
async fn bind_waiting_unix(
    path: &std::path::Path,
    wait: Duration,
    shutdown: &mut ShutdownWatch,
) -> Option<UnixListener> {
    let deadline = tokio::time::Instant::now() + wait;
    let mut waiting = false;
    loop {
        match UnixListener::bind(path) {
            Ok(listener) => return Some(listener),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::AddrInUse {
                    // The name is not merely taken; a missing directory will not fix itself by waiting.
                    log::error!("admin: cannot bind unix:{}: {e}", path.display());
                    return None;
                }
                if std::os::unix::net::UnixStream::connect(path).is_err() {
                    // Nothing answers, so the name is in the way rather than held.
                    match std::fs::symlink_metadata(path) {
                        Ok(meta) if meta.file_type().is_socket() => {
                            // A file a crashed process left behind: removing it is what makes the
                            // next start-up work without someone logging in.
                            log::warn!("admin: removing the stale socket file {}", path.display());
                            if let Err(removed) = std::fs::remove_file(path) {
                                log::error!("admin: cannot remove {}: {removed}", path.display());
                                return None;
                            }
                            continue;
                        }
                        Ok(_) => {
                            log::error!("admin: {} exists and is not a socket", path.display());
                            return None;
                        }
                        Err(looked) if looked.kind() == std::io::ErrorKind::NotFound => {}
                        Err(looked) => {
                            log::error!("admin: cannot inspect {}: {looked}", path.display());
                            return None;
                        }
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    // A live process owns the name and let nothing go: taking it would leave that one
                    // serving on an unlinked inode while this one answers on the path.
                    log::error!(
                        "admin: something is still listening on {}; stop it first",
                        path.display()
                    );
                    return None;
                }
                if !waiting {
                    // Once, not on every attempt: the wait is expected during an upgrade.
                    log::warn!(
                        "admin: unix:{} is still held ({e}); waiting up to {}s for the process \
                         being upgraded to let go",
                        path.display(),
                        wait.as_secs()
                    );
                    waiting = true;
                }
                tokio::select! {
                    // Poll fast: the name comes free the moment the old process exits, and every
                    // millisecond between that exit and our bind is a connection refused on the one
                    // address a deploy script is probing.
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                    // Stopped before the path came free: there is nothing to serve.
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
            Some(info)
                if state
                    .allow
                    .iter()
                    .any(|net| net.contains(&crate::access::normalize(info.0.ip()))) => {}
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
    /// `password` or `session`: reported by `/whoami` so the page knows whether it has a session of
    /// its own to end.
    via: &'static str,
    csrf: Option<String>,
}

/// The password or the session cookie, then -- for a cookie -- whether the request proved it came
/// from the page.
async fn authenticate(
    State(state): State<Arc<AdminState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let bearer = req.headers().contains_key(header::AUTHORIZATION);
    let address = client_address(&req, &state.real_ip);
    let reservation = if bearer {
        match state.sessions.attempt(address) {
            Ok(window) => Some(window),
            Err(wait) => {
                // 认证已经限流了,日志也得限:脚本狂刷口令时这条本身就能每请求一条。
                // 每类一分钟一条,行里带的是这一分钟里第一个来源。
                let line = format!("admin: credential attempts throttled for {address}");
                log::debug!("{line}");
                if let Some(note) = pingora::utils::log_window::note("admin:throttled") {
                    log::warn!("{line}{note}");
                }
                return throttled(wait);
            }
        }
    } else {
        None
    };
    let caller = match who_calls(&state, &req) {
        Ok(caller) => caller,
        Err(refusal) => {
            if bearer {
                let line = format!("admin: bearer authentication refused for {address}");
                log::debug!("{line}");
                if let Some(note) = pingora::utils::log_window::note("admin:bearer-refused") {
                    log::warn!("{line}{note}");
                }
            }
            return refusal.into_response();
        }
    };
    // A successful request releases only its reservation, not other clients' failed attempts.
    if let Some(window) = reservation {
        state.sessions.authenticated(address, window);
    }
    if caller.via == "metrics" && (!reads_only(req.method()) || req.uri().path() != "/metrics") {
        return err(
            StatusCode::FORBIDDEN,
            "the metrics credential only permits reading /metrics",
        );
    }
    let who = caller.name.clone();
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
    // The address the API believes the caller has, which with `real_ip_from` set is the browser
    // behind the front rather than the front -- the same rule the login throttle follows, so
    // `/whoami` is how an operator sees whether that setting is configured the way they meant.
    let address = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|_| client_address(&req, &state.real_ip).to_string());
    req.extensions_mut().insert(Whoami {
        name: who.clone(),
        via: caller.via,
        address,
    });
    inject_principal(&mut req, &who);
    next.run(req).await
}

/// The audit principal comes only from authentication; the supplied actor is an untrusted claim.
fn inject_principal(req: &mut Request, who: &str) {
    if let Some(declared) = req
        .headers()
        .get(ACTOR_HEADER)
        .and_then(|v| note_text(v.as_bytes()))
    {
        req.extensions_mut().insert(DeclaredActor(declared));
    }
    req.headers_mut().remove(ACTOR_HEADER);
    if let Ok(value) = HeaderValue::from_str(who) {
        req.headers_mut().insert(ACTOR_HEADER, value);
    }
}

/// Who this request says it is: the password in a bearer header the caller put there, or a session
/// cookie the browser sent. There is no anonymous caller -- a port with no password is a port that
/// answers nothing, which is the opposite of the old "no token configured" mode.
///
/// The header wins when both are present: someone who pasted a password into the page means that
/// password to be the credential, and a wrong one should say so rather than quietly fall back to a
/// cookie.
fn who_calls(state: &AdminState, req: &Request) -> Result<Caller, ApiError> {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if let Some(given) = given.filter(|value| value.starts_with("Bearer ")) {
        // An empty password matches nothing, not even the empty bearer header it would otherwise
        // answer to: no password means nothing gets in.
        if state
            .metrics_token
            .as_deref()
            .is_some_and(|token| !token.is_empty() && matches_token(given, token))
        {
            return Ok(Caller {
                name: "metrics".to_string(),
                via: "metrics",
                csrf: None,
            });
        }
        if state.password.is_empty() || !matches_token(given, &state.password) {
            return Err(ApiError::Unauthorized);
        }
        return Ok(Caller {
            name: state.account.clone(),
            via: "password",
            csrf: None,
        });
    }
    match cookie_value(req, SESSION_COOKIE).and_then(|id| state.sessions.resolve(&id)) {
        Some(session) => Ok(Caller {
            name: state.account.clone(),
            via: "session",
            csrf: Some(session.csrf),
        }),
        // No header and no live cookie: the same 401 a wrong password gets, so the page's one
        // reaction -- clear what it thinks it knows and show the form -- covers both.
        None => Err(ApiError::Unauthorized),
    }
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
/// The address to throttle and to name in the log: [`crate::access::RealIp`]'s answer, which is the
/// walk the `access:` rules, the rate-limit keys and the proxy's own `X-Forwarded-For` all make --
/// including the `::ffff:` un-mapping a dual-stack listener hands out, without which a front behind
/// `[::]:443` is not inside `127.0.0.1/32` and every browser on the team lands in one login bucket.
///
/// Nothing that *authorises* a request goes through here -- `allow` and the tokens read the peer,
/// which is the one thing a client cannot put in a header.
fn client_address(req: &Request, real_ip: &crate::access::RealIp) -> std::net::IpAddr {
    let Some(info) = req.extensions().get::<ConnectInfo<SocketAddr>>() else {
        // Unix sockets have no IP peer: a synthetic loopback is not proof of a trusted proxy.
        return peer_address(req);
    };
    real_ip
        .resolve(Some(info.0.ip()), req.headers())
        .unwrap_or(info.0.ip())
}

/// Whether the client spoke TLS to a front the configuration trusts (`server.admin.real_ip_from`).
/// The admin port itself is plain HTTP or a unix socket, so a TLS session in front of it is the only
/// way this page is ever served over https -- and the front is the only one who knows: the
/// recommended setup (`docs/09`) points a site of orbweb's own at this port, and that site writes
/// `X-Forwarded-Proto: https` for a request it took over TLS.
///
/// The claim is read only from a peer in `trusted`, and only the value that peer wrote -- the last
/// one, since a front appends its own. Anyone else can write that header to the plain port, and the
/// cookie it would earn is one the browser refuses to send back over http: "login does not stick".
fn served_over_https(req: &Request, real_ip: &crate::access::RealIp) -> bool {
    let Some(info) = req.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return false;
    };
    if !real_ip.trusted(info.0.ip()) {
        return false;
    }
    let Some(scheme) = req
        .headers()
        .get_all("X-Forwarded-Proto")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .rev()
        .map(str::trim)
        .find(|scheme| !scheme.is_empty())
    else {
        return false;
    };
    scheme.eq_ignore_ascii_case("https")
}

/// The `Secure` attribute, or nothing: a browser drops a `Secure` cookie it was handed over http and
/// refuses to send one it has over http, so the attribute is only free when the transport really was
/// TLS. Both cookies carry it together -- the CSRF value is read back into a header by the page, and
/// a page loaded over https cannot read an http-only cookie either.
fn secure_attr(req: &Request, real_ip: &crate::access::RealIp) -> &'static str {
    if served_over_https(req, real_ip) {
        "; Secure"
    } else {
        ""
    }
}

/// Compare without a short-circuiting byte loop: a wrong token then leaks only its length.
fn matches_token(header_value: &str, token: &str) -> bool {
    let Some(given) = header_value.strip_prefix("Bearer ") else {
        return false;
    };
    secret_matches(given, token)
}

/// The constant-time comparison behind both the bearer token and the CSRF header.
/// 常量时间比较。`ai_proxy` 的客户端密钥走的是同一把尺子 —— 网关密钥是可以被在线试的。
pub(crate) fn secret_matches(given: &str, want: &str) -> bool {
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
    /// The admin account's password, verbatim. There is no username field: there is one account per
    /// process, named by `server.admin.account`, and the password is the half that changes per box.
    password: String,
}

fn throttled(wait: Duration) -> Response {
    let secs = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() > 0))
        .max(1);
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, secs.to_string())],
        Json(json!({"error": "too many credential attempts", "retry_after": secs})),
    )
        .into_response()
}

/// `POST /login`: trade a token for a session cookie, so a browser can hold the page open without
/// keeping the credential in its own storage -- where every script on the origin could read it, and
/// where it would outlive the tab.
async fn login(State(state): State<Arc<AdminState>>, req: Request) -> Response {
    let address = client_address(&req, &state.real_ip);
    // Read before the body takes the request: the transport claim is a header, and the cookie that
    // carries it goes out only if the password turns out to be right.
    let secure = secure_attr(&req, &state.real_ip);
    let reservation = match state.sessions.attempt(address) {
        Ok(window) => window,
        Err(wait) => {
            let line = format!("admin: credential attempts throttled for {address}");
            log::debug!("{line}");
            if let Some(note) = pingora::utils::log_window::note("admin:throttled") {
                log::warn!("{line}{note}");
            }
            return throttled(wait);
        }
    };
    if state.password.is_empty() {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "this process has no admin password to check against: it could not generate one and \
             `server.admin.password` is not set",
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
            "expected `{\"password\":\"<the admin password>\"}`",
        );
    };
    if !secret_matches(&body.password, &state.password) {
        let line = format!("admin: login refused for {address}");
        log::debug!("{line}");
        if let Some(note) = pingora::utils::log_window::note("admin:login-refused") {
            log::warn!("{line}{note}");
        }
        return err(StatusCode::UNAUTHORIZED, "that is not the admin password");
    }
    state.sessions.authenticated(address, reservation);
    let Some(issued) = state.sessions.issue() else {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "no randomness for a session id",
        );
    };
    let max_age = issued.max_age_in.as_secs();
    // `Lax`, not `Strict`: a link to the page from a chat message should still be the page you are
    // logged into, and a cross-site *sub*request (the CSRF case) is what Lax already refuses.
    let session_cookie = format!(
        "{SESSION_COOKIE}={}; Path=/; HttpOnly; SameSite=Lax{secure}; Max-Age={max_age}",
        issued.id
    );
    let csrf_cookie = format!(
        "{CSRF_COOKIE}={}; Path=/; SameSite=Lax{secure}; Max-Age={max_age}",
        issued.csrf
    );
    let name = state.account.clone();
    log::info!("admin: `{name}` logged in from {address} (session for {max_age}s)");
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
            "name": name,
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
    // The attributes have to match the ones the cookie was set with: a `Secure` cookie is cleared by
    // a `Secure` deletion, and the front that said https at login says it at logout too.
    let secure = secure_attr(&req, &state.real_ip);
    (
        StatusCode::OK,
        axum::response::AppendHeaders([
            (
                header::SET_COOKIE,
                format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax{secure}; Max-Age=0"),
            ),
            (
                header::SET_COOKIE,
                format!("{CSRF_COOKIE}=; Path=/; SameSite=Lax{secure}; Max-Age=0"),
            ),
        ]),
        Json(json!({ "ok": true, "revoked": revoked })),
    )
        .into_response()
}

/// `{"ok": true, "version": …}` for an accepted change, plus what it did.
fn accepted(version: u64, sites_before: usize, sites_after: usize) -> Response {
    accepted_extra(version, sites_before, sites_after, &[])
}

/// The `{"ok": true, "version": …}` tail every accepted write answers with, plus whatever the
/// handler needs to say about *this* kind of acceptance. Only the staged `PUT /config` uses the
/// extras, so every other endpoint's contract stays exactly as documented.
fn accepted_extra(
    version: u64,
    sites_before: usize,
    sites_after: usize,
    extra: &[(&str, serde_json::Value)],
) -> Response {
    let mut body = json!({
        "ok": true,
        "version": version,
        "sites_before": sites_before,
        "sites_after": sites_after,
    });
    let map = body
        .as_object_mut()
        .expect("the literal above is an object");
    for (key, value) in extra {
        map.insert((*key).to_string(), value.clone());
    }
    Json(body).into_response()
}

/// Run one of the `Applier`'s synchronous operations on the blocking pool.
///
/// Everything in `src/reload.rs` that matters is blocking work: read the files, parse, validate,
/// rebuild every site table, fsync the write. Seconds on a big configuration -- the bcrypt users
/// are re-verified on every reload (`router.rs`) -- and this runtime is the one every `/logs/stream`
/// connection is sitting on, so an apply run inline freezes the log tail of everyone watching while
/// someone else's save goes through. `src/reload.rs`'s own two services (the `SIGHUP` handler and
/// the config watcher) go through here too: their applies are the same work on a different runtime.
pub(crate) async fn blocking<T, F>(work: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .expect("a blocking configuration task is never cancelled")
}

/// Where a whole-configuration change comes from, owned so the `Applier` can run on the blocking
/// pool: the files as they are on disk, or text that goes into the entry file first.
enum Write {
    /// Re-read the entry file and its fragments: `POST /reload`.
    Files,
    /// Text to put in the entry file: `PUT /config`.
    Entry(String),
}

/// Run one whole-configuration change past the `Applier` and answer with what it did.
///
/// `note` is the caller's `X-Orbweb-Note` text: it goes to [`Applier::apply`] for the audit row, and
/// its [`note_tail`] onto the log line this function owns.
///
/// `on` is what the caller's `If-Match` asked for; the `Applier` checks it again with the apply lock
/// in hand, which is the half that makes it a precondition rather than a hint.
///
/// `key` is the log-window key for a refusal: a route template written at the call site, never the
/// built `what` -- that one carries the resource name, and a name is the caller's string, so keying
/// per name hands the caller the number of windows.
async fn apply_config(
    state: &Arc<AdminState>,
    write: Write,
    on: IfMatch,
    what: &str,
    key: &str,
    actor: &str,
    note: Option<&str>,
) -> Result<Response, ApiError> {
    let applier = state.applier.clone();
    let who = actor.to_string();
    let why = note.map(str::to_string);
    let outcome = blocking(move || match write {
        Write::Files => applier.apply_on(on, Source::File, &who, why.as_deref()),
        Write::Entry(text) => applier.apply_on(on, Source::Text(&text), &who, why.as_deref()),
    })
    .await
    .map_err(ApiError::Reject);
    let tail = note_tail(note);
    // Which endpoint the change came from is the half of the log line nobody else knows, so it is
    // logged here rather than where the status is chosen.
    match &outcome {
        Ok(applied) => log::info!(
            "admin {what}: configuration {} applied by `{actor}`{tail}",
            applied.version
        ),
        Err(error) => {
            // A script retrying one bad file makes this a per-request line. Nothing is lost by
            // windowing it: the whole refusal goes back in the HTTP response body, and the per-event
            // line still goes to `debug` (the audit log is not what covers this -- `Applier::record`
            // takes a spent version, so it only ever sees accepted changes). Keyed per endpoint, so a
            // loop on one endpoint cannot hide a first refusal on another.
            let line = format!("admin {what} refused: {}{tail}", error.message());
            log::debug!("{line}");
            if let Some(note) = pingora::utils::log_window::note(&format!("admin:refused:{key}")) {
                log::warn!("{line}{note}");
            }
        }
    }
    let applied = outcome?;
    Ok(accepted(
        applied.version,
        applied.sites_before,
        applied.sites_after,
    ))
}

/// What a write to one of the configuration's own files did.
enum Written {
    /// The text moved in and a version was spent.
    Applied(u64),
    /// The file already held exactly this text; the sentence names which file said so. No version
    /// was spent, and the caller has to be told that in the body, not just in the log: the Web UI
    /// branches on `unchanged` to say "文件里已经是这个内容" instead of reporting a success that
    /// mints nothing (`docs/07-admin-api.md`, `web/src/api/types.ts`).
    Unchanged(String),
}

/// The one write path for a file the running configuration reads. Where the caller's entry lives
/// decides *how* the change goes in -- the entry file is validated as a whole configuration before a
/// byte of it moves, a fragment has to be on the disk to be validated at all -- and the answer is
/// the `{"ok": true, "version": …}` tail with the handler's own fields added to it.
///
/// `note` is the caller's `X-Orbweb-Note` text, for the audit row; every line this path writes gets
/// its [`note_tail`], a refusal most of all -- a change that was said no to is the one whose reason
/// somebody will go looking for.
///
/// `on` is the caller's `If-Match`, re-checked by the `Applier` under the apply lock.
///
/// `key` is the log-window key for a refusal, a route template written at the call site: `what` here
/// is built by `format!("PUT /sites/{name}")`, and a name is the caller's string -- keying per name
/// would write one warning per name per minute, which is the flood the window exists to stop.
#[allow(clippy::too_many_arguments)]
async fn write_file(
    state: &Arc<AdminState>,
    snapshot: ConfigSnapshot,
    path: &std::path::Path,
    text: &str,
    on: IfMatch,
    what: &str,
    key: &str,
    actor: &str,
    note: Option<&str>,
    extra: &[(&str, serde_json::Value)],
) -> Result<Response, ApiError> {
    let applier = state.applier.clone();
    let path = path.to_path_buf();
    let text = text.to_string();
    let who = actor.to_string();
    let why = note.map(str::to_string);
    let outcome = blocking(move || {
        match applier.apply_snapshot_edit(&snapshot, on, &path, &text, &who, why.as_deref()) {
            Ok(applied) => Ok(Written::Applied(applied.version)),
            Err(EditError::Io(message)) => Err(ApiError::Io(message)),
            // The version moved while this write queued behind whoever held the apply lock; nothing
            // was written, so the answer is the plain `412` and not a refusal about the text.
            Err(EditError::Stale(reject)) => Err(ApiError::Reject(reject)),
            // Nothing moved and no version was spent; the answer is still `ok`, because the caller
            // asked for the file to say this and it does. Which file already said it is the
            // `Applier`'s to name, and a write that changed nothing is otherwise invisible.
            Err(EditError::NoChange(message)) => Ok(Written::Unchanged(message)),
            Err(EditError::Refused { reject, restored }) => Err(ApiError::Refused {
                path,
                reject,
                restored,
            }),
        }
    })
    .await;
    let tail = note_tail(note);
    let mut body = serde_json::Map::new();
    body.insert("ok".to_string(), json!(true));
    match outcome {
        Ok(Written::Applied(version)) => {
            log::info!("admin {what}: configuration {version} applied by `{actor}`{tail}")
        }
        Ok(Written::Unchanged(message)) => {
            log::debug!("admin {what}: {message}{tail}");
            body.insert("unchanged".to_string(), json!(true));
            body.insert("note".to_string(), json!(message));
        }
        // A disk that would not answer is not a refusal. `refused` in this file means the applier
        // said no to a configuration; a full disk or a deleted fragment has to stay findable
        // without dragging every genuine refusal into the grep with it.
        Err(error @ ApiError::Io(_)) => {
            log::error!("admin {what}: {}{tail}", error.message());
            return Err(error);
        }
        Err(error) => {
            // The same window as the other refusal lines: one warning per endpoint per minute, the
            // count of the suppressed ones in the tail, every event still in `debug`.
            let line = format!("admin {what} refused: {}{tail}", error.message());
            log::debug!("{line}");
            if let Some(note) = pingora::utils::log_window::note(&format!("admin:refused:{key}")) {
                log::warn!("{line}{note}");
            }
            return Err(error);
        }
    }
    // The version as it stands now: the new one for a change that applied, the one still running
    // for a file that already held the text.
    body.insert("version".to_string(), json!(state.applier.version()));
    for (key, value) in extra {
        body.insert((*key).to_string(), value.clone());
    }
    Ok(Json(serde_json::Value::Object(body)).into_response())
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
    let snapshot = state.applier.runtime_snapshot();
    let live_sites = snapshot
        .tables()
        .iter()
        .flat_map(|table| table.sites())
        .map(|site| Arc::clone(&site.name))
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let listeners = state
        .applier
        .tables()
        .iter()
        .zip(snapshot.tables())
        .map(|(listener, routes)| {
            json!({
                "listen": listener.listen_id(),
                "addr": listener.addr(),
                "sites": routes.site_count(),
                "tls": listener.tls(),
                "h2": listener.h2(),
                // Worker threads this listener's runtime actually has; the page shows it next to
                // what the file asks for, so a `listen[].threads` edit waiting for `--upgrade` is
                // visible instead of silent.
                "threads": listener.threads(),
            })
        })
        .collect::<Vec<_>>();
    let cache = crate::cache::handle().map(|store| {
        let (inflight_bytes, inflight_fills, fill_rejected, fill_discarded) = store.fill_stats();
        json!({
            "entries": store.entry_count(),
            "bytes_held": store.bytes_held(),
            "budget": store.budget(),
            "inflight_bytes": inflight_bytes,
            "inflight_fills": inflight_fills,
            "fill_rejected": fill_rejected,
            "fill_discarded": fill_discarded,
        })
    });
    Json(json!({
        "version": state.applier.version(),
        "pid": std::process::id(),
        "uptime_secs": state.started.elapsed().as_secs(),
        "config": state.applier.path().display().to_string(),
        // The snapshot this process fell back to, or null when the entry file is what is serving.
        "fallback": state
            .applier
            .fallback()
            .map(|dir| dir.display().to_string()),
        "sites": live_sites,
        "listeners": listeners,
        "upstreams": snapshot.pools(),
        "cache": cache,
        "static_io": { "rejected": crate::proxy::static_io_rejected() },
        // Milliseconds from the start of this process's handover, absent on a cold start.
        "handover": crate::reload::handover_trace().map(|(from_pid, phases)| {
            serde_json::json!({
                "from_pid": from_pid,
                "phases": phases.into_iter()
                    .map(|(phase, ms)| serde_json::json!({"phase": phase, "ms": ms}))
                    .collect::<Vec<_>>(),
            })
        }),
    }))
    .into_response()
}

/// 配置说明页的数据:上面那篇指南的章节,加按小节归并好的字段表。解析一次缓在 `configdocs`
/// 里,每次请求只是把同一棵树序列化一遍。
async fn config_docs() -> Result<Json<serde_json::Value>, ApiError> {
    let value = serde_json::to_value(configdocs::page())
        .map_err(|e| ApiError::Io(format!("encode config docs: {e}")))?;
    Ok(Json(value))
}

/// 字段全表的原文:页面上的「完整参考」链接,和想直接 `curl` 的人。
async fn config_docs_raw() -> Response {
    markdown(configdocs::MARKDOWN)
}

/// 指南的原文。
async fn config_guide_raw() -> Response {
    markdown(configdocs::GUIDE)
}

/// 完整实例的原文,给人直接下载回去改。
async fn config_example_raw() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/yaml; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("inline; filename=\"full-example.yaml\""),
            ),
        ],
        configdocs::EXAMPLE,
    )
        .into_response()
}

fn markdown(text: &'static str) -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/markdown; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        text,
    )
        .into_response()
}

/// `GET /config` — the entry file as it is on disk, with the version as its `ETag`.
async fn get_config(State(state): State<Arc<AdminState>>) -> Result<Response, ApiError> {
    let applier = state.applier.clone();
    let snapshot = blocking(move || applier.read_snapshot())
        .await
        .map_err(ApiError::Io)?;
    let (path, text) = snapshot
        .files
        .into_iter()
        .next()
        .ok_or_else(|| ApiError::Io("empty configuration snapshot".into()))?;
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("text/yaml")),
            (
                header::ETAG,
                HeaderValue::from_str(&etag(snapshot.version))
                    .unwrap_or_else(|_| HeaderValue::from_static("\"0\"")),
            ),
            (
                HeaderName::from_static("x-orbweb-pending"),
                HeaderValue::from_static(if snapshot.pending { "true" } else { "false" }),
            ),
            (
                HEADER_FILE,
                HeaderValue::from_str(&path.display().to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("?")),
            ),
        ],
        text,
    )
        .into_response())
}

/// `POST /check` — validate a body as the entry file; nothing is written or swapped.
async fn check(State(state): State<Arc<AdminState>>, body: String) -> Result<Response, ApiError> {
    let applier = state.applier.clone();
    let errors = blocking(move || applier.check_text(&body)).await;
    if errors.is_empty() {
        return Ok(Json(json!({ "ok": true })).into_response());
    }
    Err(ApiError::Errors(errors))
}

/// `PUT /config` — replace the entry file. `If-Match` is required so a Web UI holding a stale
/// copy cannot silently overwrite a change made underneath it.
async fn put_config(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    note: Note,
    body: String,
) -> Result<Response, ApiError> {
    let on = match precondition(&state, &headers) {
        Err(stale) => return Ok(stale),
        Ok(on) => on,
    };
    let tail = note_tail(note.text());
    if !wants_stage(&headers) {
        return apply_config(
            &state,
            Write::Entry(body),
            on,
            "PUT /config",
            "PUT /config",
            &actor(&headers),
            note.text(),
        )
        .await;
    }
    // Staged: the same validation, the same file, and a structural difference that is reported
    // instead of fatal. A change that turns out to be applicable is applied by the same call, so
    // the caller never has to know which one it sent.
    let applier = state.applier.clone();
    let actor_name = actor(&headers);
    let who = actor_name.clone();
    let why = note.text().map(str::to_string);
    let outcome = blocking(move || applier.apply_or_stage(on, &body, &who, why.as_deref())).await;
    match &outcome {
        Ok(applied) if applied.staged.is_empty() => log::info!(
            "admin PUT /config: configuration {} applied by `{actor_name}`{tail}",
            applied.version
        ),
        Ok(applied) => log::info!(
            "admin PUT /config: 版本 {} 写进文件但没应用({}) by `{actor_name}`{tail}",
            applied.version,
            applied.staged.join("、")
        ),
        Err(error) => {
            // Windowed under the same key as `apply_config`'s refusal for this endpoint.
            let line = format!("admin PUT /config refused: {}{tail}", error.message());
            log::debug!("{line}");
            if let Some(note) = pingora::utils::log_window::note("admin:refused:PUT /config") {
                log::warn!("{line}{note}");
            }
        }
    }
    let applied = outcome.map_err(ApiError::Reject)?;
    let extra: Vec<(&str, serde_json::Value)> = if applied.staged.is_empty() {
        Vec::new()
    } else {
        vec![
            ("applied", json!(false)),
            ("restart_required", json!(true)),
            ("structural", json!(applied.staged)),
        ]
    };
    Ok(accepted_extra(
        applied.version,
        applied.sites_before,
        applied.sites_after,
        &extra,
    ))
}

/// The `If-Match` every write needs: `Some(response)` when the caller is holding a stale copy.
/// The version is the one `GET /config` returned as its `ETag`, so a UI's read-modify-write
/// either lands on the configuration it read or is refused instead of overwriting someone else.
/// `Err(response)` is the `412` this write is answered with; `Ok(IfMatch)` says it may go through,
/// and carries the version the `Applier` re-checks with the apply lock in hand
/// ([`crate::reload::Applier::stale`]). This first answer is what keeps a client that is obviously
/// behind from queueing behind a slow apply only to be refused; it is not the answer that counts,
/// because the version can move while the write waits for that lock.
fn precondition(state: &Arc<AdminState>, headers: &HeaderMap) -> Result<IfMatch, Response> {
    let current = state.applier.version();
    let given = headers
        .get(header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(str::trim);
    let stale = |pending_edit: bool| {
        err(
            StatusCode::PRECONDITION_FAILED,
            &Reject::Stale {
                current,
                pending_edit,
            }
            .message(),
        )
    };
    match given {
        // `*` means "I know the file may have moved, write it anyway".
        Some("*") => Ok(IfMatch::Any),
        Some(value) if value.trim_matches('"') == current.to_string() => {
            // The version moves when the file's bytes move: on an apply, and on a staged write
            // (`X-Orbweb-Stage`) that could not be applied. An edit made in an editor is on
            // the disk but not applied yet -- with `watch_config: 0`, the default, nothing applies
            // it -- so writing now would delete that edit and answer `200` while doing it. That is
            // the accident `If-Match` exists to prevent, so the check looks at the files as well
            // as at the number.
            if state.applier.config_changed() {
                return Err(stale(true));
            }
            Ok(IfMatch::Version(current))
        }
        Some(_) | None => Err(stale(false)),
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
    note: Note,
    Json(body): Json<ServersBody>,
) -> Result<Response, ApiError> {
    let on = match precondition(&state, &headers) {
        Err(stale) => return Ok(stale),
        Ok(on) => on,
    };
    if body.servers.is_empty() {
        return Err(ApiError::Status(
            StatusCode::UNPROCESSABLE_ENTITY,
            "`servers` needs at least one address: an empty pool answers 502 for every request"
                .to_string(),
        ));
    }
    let Some((path, text, span, snapshot)) = locate(
        &state,
        "upstream",
        &name,
        |text, name| defines_name(text, name, "upstreams"),
        edit::servers_span,
    )
    .await?
    else {
        return Err(not_found(&state, "upstream", &name));
    };
    let block = edit::servers_block(&body.servers, span.key_indent, span.item_indent);
    let edited = edit::splice(&text, &span.span, &block);
    // Say what the pool is now, so the caller does not need a second round trip to confirm it.
    write_file(
        &state,
        snapshot,
        &path,
        &edited,
        on,
        &format!("PUT /upstreams/{name}/servers"),
        "PUT /upstreams/*/servers",
        &actor(&headers),
        note.text(),
        &[
            ("upstream", json!(name)),
            (
                "servers",
                json!(
                    body.servers
                        .iter()
                        .map(ServerEntry::addr)
                        .collect::<Vec<_>>()
                ),
            ),
        ],
    )
    .await
}

/// `GET /sites/{name}` — one site, as its own YAML document, with the file that defines it in
/// `X-Orbweb-File`. The text is the file's own lines, so comments the operator left inside the
/// entry are still there; the `ETag` is the configuration version `PUT` will need.
async fn get_site(
    State(state): State<Arc<AdminState>>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let Some((path, text, span, snapshot)) =
        locate(&state, "site", &name, defines_site, edit::site_span).await?
    else {
        return Err(not_found(&state, "site", &name));
    };
    let block = lines_of_span(&text, &span.span);
    let version = etag(snapshot.version);
    Ok((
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
            (
                HeaderName::from_static("x-orbweb-pending"),
                HeaderValue::from_static(if snapshot.pending { "true" } else { "false" }),
            ),
        ],
        format!("{block}\n"),
    )
        .into_response())
}

/// One entry's own lines, exactly as the file holds them -- the comments the operator left inside
/// the entry included, which is why this reads the file rather than the parsed configuration.
fn lines_of_span(text: &str, span: &edit::Span) -> String {
    text.lines()
        .skip(span.start)
        .take(span.end - span.start)
        .collect::<Vec<_>>()
        .join("\n")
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
    note: Note,
    body: String,
) -> Result<Response, ApiError> {
    let on = match precondition(&state, &headers) {
        Err(stale) => return Ok(stale),
        Ok(on) => on,
    };
    let site = one_site_yaml(&body)?;
    body_name_matches_path(
        &site,
        &name,
        |found, name| {
            format!(
                "the body's `name` is `{found}`, the path says `{name}`: renaming a site means \
                 writing the new one and removing the old, not editing this one"
            )
        },
        "the body has no `name`, which is how the site to replace is chosen",
    )?;

    let Some((path, text, span, snapshot)) =
        locate(&state, "site", &name, defines_site, edit::site_span).await?
    else {
        return Err(not_found(&state, "site", &name));
    };
    // The caller's own text, not a re-render of what it parsed: a comment typed into the editor
    // has to come back out of the file, which is the whole point of editing one entry at a time.
    // The one thing the file keeps for itself is the entry's `&anchor`, which `*anchor` elsewhere
    // in the file resolves through.
    let block = edit::site_text(&body, span.item_indent, span.anchor.as_deref());
    let edited = edit::splice(&text, &span.span, &block);
    write_file(
        &state,
        snapshot,
        &path,
        &edited,
        on,
        &format!("PUT /sites/{name}"),
        "PUT /sites/*",
        &actor(&headers),
        note.text(),
        &[
            ("site", json!(name)),
            ("file", json!(path.display().to_string())),
        ],
    )
    .await
}

/// `DELETE /sites/{name}` — cut one site's entry out of the file that defines it.
///
/// The entry's own lines go and nothing else does: the comment above an entry is not the entry's, so
/// it stays with the file -- deleting a note nobody asked to delete is how a narrow edit turns into a
/// rewrite. Validation is the ordinary one, so the refusal cases explain themselves: removing the
/// last site is refused with `no \`sites\` defined` (orbweb serves no site at all is not a state worth
/// writing), and so is removing an `&anchor` that something else in the file resolves through.
///
/// Nothing here is undoable. The page says so before it asks; the only snapshot the process keeps is
/// the one a failed start falls back to, which is not a way back from a deliberate delete.
async fn delete_site(
    State(state): State<Arc<AdminState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    note: Note,
) -> Result<Response, ApiError> {
    let on = match precondition(&state, &headers) {
        Err(stale) => return Ok(stale),
        Ok(on) => on,
    };
    let Some((path, text, span, snapshot)) =
        locate(&state, "site", &name, defines_site, edit::site_span).await?
    else {
        return Err(not_found(&state, "site", &name));
    };
    write_file(
        &state,
        snapshot,
        &path,
        &edit::splice(&text, &span.span, ""),
        on,
        &format!("DELETE /sites/{name}"),
        "DELETE /sites/*",
        &actor(&headers),
        note.text(),
        &[
            ("site", json!(name)),
            ("file", json!(path.display().to_string())),
        ],
    )
    .await
}

/// The body's `name` has to name the site the caller addressed: a `PUT /sites/{name}` whose body
/// names another site would write that other site's text over the entry the path pointed at, which
/// reads like a rename and is not one. Both halves of the refusal are spelled by the caller because
/// `PUT /sites/{name}` and `POST /check/site` have different things to say about it -- what they
/// agree on is that a mismatch is a `422` and that nothing gets written or checked.
fn body_name_matches_path(
    site: &Yaml,
    name: &str,
    mismatch: impl FnOnce(&str, &str) -> String,
    no_name: &str,
) -> Result<(), ApiError> {
    match site.get("name").and_then(Yaml::as_str) {
        Some(found) if found == name => Ok(()),
        Some(found) => Err(ApiError::Status(
            StatusCode::UNPROCESSABLE_ENTITY,
            mismatch(found, name),
        )),
        None => Err(ApiError::Status(
            StatusCode::UNPROCESSABLE_ENTITY,
            no_name.to_string(),
        )),
    }
}

/// Read a request body as exactly one site: a bare mapping (`name: …`) or the one-item list
/// `GET /sites/{name}` returns, so the text a client read is the text it can write back. Shared by
/// `PUT /sites/{name}` and `POST /check/site`, which must refuse the same shapes for the same
/// reasons or a body that checks is not a body that saves.
fn one_site_yaml(body: &str) -> Result<Yaml, ApiError> {
    let doc: Yaml = match serde_yaml_ng::from_str(body) {
        Ok(doc) => doc,
        Err(e) => {
            return Err(ApiError::Status(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("the body is not a YAML document: {e}"),
            ));
        }
    };
    let wrong = |message: String| ApiError::Status(StatusCode::UNPROCESSABLE_ENTITY, message);
    match &doc {
        Yaml::Mapping(map) => Ok(Yaml::Mapping(map.clone())),
        Yaml::Sequence(items) if items.len() == 1 => Ok(items[0].clone()),
        Yaml::Sequence(items) => Err(wrong(format!(
            "the body is {} sites; PUT /sites/{{name}} takes one, PUT /config takes the file",
            items.len()
        ))),
        _ => Err(wrong(
            "the body must be a site mapping (`name: …`) or a list holding exactly one".to_string(),
        )),
    }
}

/// Who got past [`authenticate`], attached to the request for `GET /whoami`. On a unix socket
/// there is no source address to report, which is the truth rather than a gap: the socket's own
/// permissions are what let this caller through.
#[derive(Clone)]
struct Whoami {
    name: String,
    /// How this caller authenticated: `password` or `session`. The page shows a 退出 button only for
    /// the second -- there is nothing to end otherwise.
    via: &'static str,
    address: Option<String>,
}

/// `GET /whoami`: the account that just authenticated, and nothing else. Deliberately not a guess
/// from the password -- it is what the middleware already decided.
async fn whoami(Extension(who): Extension<Whoami>) -> Response {
    Json(json!({
        "name": who.name,
        "via": who.via,
        "address": who.address,
    }))
    .into_response()
}

/// `GET /sites`: one row per `sites:` entry in the files the running configuration reads, with the
/// two things a list cannot leave out -- whether the block is actually live, and which file a write
/// would edit. `GET /status` counts sites per listener; this is the row-level view the UI needs.
async fn list_sites(State(state): State<Arc<AdminState>>) -> Result<Response, ApiError> {
    // The entry file is parsed whole here (the list answers for every site at once) and every file
    // the configuration reads is opened to find which one defines which name, so this belongs on the
    // blocking pool for the same reason a write does.
    let applier = state.applier.clone();
    let (cfg, defined_in, pending, pending_files) = blocking(move || {
        let snapshot = applier.read_snapshot().map_err(ApiError::Io)?;
        let cfg = match Config::load_with(applier.path(), &|path| {
            snapshot
                .files
                .iter()
                .find(|(file, _)| file == path)
                .map(|(_, text)| text.clone())
                .or_else(|| {
                    snapshot
                        .mime
                        .as_ref()
                        .filter(|(file, _)| file == path)
                        .and_then(|(_, text)| text.clone())
                })
                .or_else(|| {
                    snapshot
                        .ca_files
                        .iter()
                        .find(|(file, _)| file == path)
                        .map(|(_, text)| text.clone())
                })
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "file not in configuration snapshot",
                    )
                })
        }) {
            Ok(cfg) => cfg,
            Err(errors) => {
                return Err(ApiError::Status(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    errors.join("; "),
                ));
            }
        };
        // One read per file, then a name lookup per site: the same scan `locate` does, for every
        // name at once instead of one at a time.
        let defined_in: Vec<(PathBuf, Vec<String>)> = snapshot
            .files
            .into_iter()
            .filter_map(|(file, text)| defined_names(&text, "sites").map(|names| (file, names)))
            .collect();
        Ok((cfg, defined_in, snapshot.pending, snapshot.pending_files))
    })
    .await?;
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
            let site_pending = pending
                && defined
                    .map(|(file, _)| pending_files.iter().any(|p| p == file))
                    .unwrap_or(true);
            json!({
                "name": site.name,
                "server_names": site.server_names,
                "listen": site.listen,
                "default_site": site.default_site,
                "enabled": site.enabled,
                // On disk but not in the tables: someone edited the file that defines *this* site
                // and no reload has taken it. Only that file's rows go stale -- an untouched site
                // still answers from the tables it was applied into.
                "live": defined.is_some() && !site_pending,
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
    // Backends the files define but no pool is serving: a staged write (`X-Orbweb-Stage`) puts a
    // new `upstreams:` entry in the file, and it needs `--upgrade` before anything can route to it.
    // The 后端页 shows these as rows of their own -- a backend that was just created and then
    // vanished from the list reads as a failed write, which is the opposite of what happened.
    let live: Vec<String> = state
        .pools
        .status()
        .into_iter()
        .map(|row| row.name)
        .collect();
    let pending: Vec<&str> = cfg
        .upstreams
        .keys()
        .map(String::as_str)
        .filter(|name| !live.iter().any(|live| live == name))
        .collect();
    Ok(Json(json!({ "sites": sites, "pending_upstreams": pending })).into_response())
}

/// The names one file's own YAML defines directly under a top-level section: `sites:` is a list that
/// names its entries by their `name:` key, `upstreams:` is a mapping keyed by the name itself. Both
/// questions -- "does this file define it" and "which ones does it define" -- are the same parse, so
/// they are the same function. `None` is "no such section, or this file does not parse", which is
/// what `locate` and the list walk past: a file the parser dislikes defines nothing here, and the
/// configuration that is running has already said whether it reads it.
fn defined_names(text: &str, section: &str) -> Option<Vec<String>> {
    serde_yaml_ng::from_str::<Yaml>(text).ok().and_then(|doc| {
        let entries = doc.get(section)?;
        if let Some(items) = entries.as_sequence() {
            return Some(
                items
                    .iter()
                    .filter_map(|item| item.get("name").and_then(Yaml::as_str).map(str::to_string))
                    .collect(),
            );
        }
        let names = entries
            .as_mapping()?
            .keys()
            .filter_map(|key| key.as_str().map(str::to_string))
            .collect();
        Some(names)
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
    note: Note,
    Json(body): Json<EnabledBody>,
) -> Result<Response, ApiError> {
    let on = match precondition(&state, &headers) {
        Err(stale) => return Ok(stale),
        Ok(on) => on,
    };
    let Some((path, text, span, snapshot)) =
        locate(&state, "site", &name, defines_site, edit::site_span).await?
    else {
        return Err(not_found(&state, "site", &name));
    };
    let block = format!("{}\n", lines_of_span(&text, &span.span));
    let replacement = match edit::set_enabled(&block, body.enabled) {
        Ok(block) => block,
        Err(e) => {
            return Err(ApiError::Status(StatusCode::UNPROCESSABLE_ENTITY, e));
        }
    };
    let edited = edit::splice(&text, &span.span, &replacement);
    write_file(
        &state,
        snapshot,
        &path,
        &edited,
        on,
        &format!("PUT /sites/{name}/enabled"),
        "PUT /sites/*/enabled",
        &actor(&headers),
        note.text(),
        &[
            ("site", json!(name)),
            ("enabled", json!(body.enabled)),
            ("file", json!(path.display().to_string())),
        ],
    )
    .await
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
) -> Result<Response, ApiError> {
    let site = one_site_yaml(&body.text)?;
    body_name_matches_path(
        &site,
        &body.name,
        |found, name| {
            format!(
                "the body's `name` is `{found}`, the request names `{name}`: checking a new site \
                 means checking the whole file with it added"
            )
        },
        "the body has no `name`, which is the site being replaced",
    )?;
    let Some((path, text, span, _snapshot)) =
        locate(&state, "site", &body.name, defines_site, edit::site_span).await?
    else {
        return Err(not_found(&state, "site", &body.name));
    };
    let block = edit::site_text(&body.text, span.item_indent, span.anchor.as_deref());
    let edited = edit::splice(&text, &span.span, &block);
    // The candidate is substituted into the file walk in memory: no write, no fsync, and no standing
    // in the apply lock's way while a reload is trying to take it.
    let applier = state.applier.clone();
    let errors = blocking(move || applier.check_file_edit(&path, &edited)).await;
    if errors.is_empty() {
        return Ok(Json(json!({ "ok": true })).into_response());
    }
    Err(ApiError::Errors(errors))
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
async fn put_log_level(note: Note, Json(body): Json<LogLevelBody>) -> Response {
    let tail = note.tail();
    let level = match crate::logger::parse_level(&body.level) {
        Ok(level) => level,
        Err(e) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!("{e}; use one of {}", crate::logger::LEVEL_NAMES.join(", ")),
            );
        }
    };
    // An operator action, not a fault, so `info` -- and written *before* the threshold moves, which
    // is the one ordering that keeps "who turned the log off" on the record: at `info` this line
    // still passes the filter that is in force right now. Set the level first and a move to
    // `off`/`error` would filter out its own explanation, which is why this line used to sit at
    // `error`. What is left when a change goes unrecorded: `GET /log/level` says where the process
    // stands, and the access log has the `PUT /log/level` line either way.
    let name = crate::logger::name(level);
    match &body.target {
        Some(target) => {
            log::info!("log level for {target} set to {name} over the Admin API{tail}")
        }
        None => log::info!("log level set to {name} over the Admin API{tail}"),
    }
    crate::logger::set(level, body.target.as_deref());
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
async fn issue_cert(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    note: Note,
    Json(body): Json<IssueBody>,
) -> Result<Response, ApiError> {
    let Some(acme) = &state.acme else {
        return Err(ApiError::Status(
            StatusCode::UNPROCESSABLE_ENTITY,
            "server.auto_tls is not configured, so there is no CA to order from".to_string(),
        ));
    };
    let tail = note.tail();
    // `acme.rs` logs the order it sends; these two lines are the endpoint's own record of who asked
    // and who said no, which is what a note has to ride on -- an issuance changes nothing in the
    // configuration, so the audit row and the version never see it either.
    match acme.issue_now(&body.site, body.force).await {
        Ok(summary) => {
            log::info!(
                "admin POST /certs/issue: order for site `{}` sent by `{}`{tail}",
                body.site,
                actor(&headers)
            );
            Ok(Json(summary).into_response())
        }
        Err(e) => {
            // Same window as the write endpoints: an operator retrying an order in a loop is the
            // only way to produce these, and the loop's answer is in the response body anyway.
            let line = format!("admin POST /certs/issue refused: {e}{tail}");
            log::debug!("{line}");
            if let Some(note) = pingora::utils::log_window::note("admin:refused:POST /certs/issue")
            {
                log::warn!("{line}{note}");
            }
            Err(ApiError::Issue(e))
        }
    }
}

#[derive(Deserialize)]
struct PurgeBody {
    url: Option<String>,
    prefix: Option<String>,
    site: Option<String>,
    /// `{"all": true}`: drop everything this process stores. `false` is not a target, so it lands
    /// in the "give exactly one" refusal like a body that named nothing.
    all: Option<bool>,
}

/// A purge target that cannot be a cache key: the store would answer "purged 0" to a request that
/// was simply wrong, so the sentence naming the target says what a key is made of instead.
fn not_a_key(target: &str) -> ApiError {
    ApiError::Status(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "`{target}` has to start with `http://` or `https://`: a cache key is built from the \
             scheme, host and path of the request that stored it"
        ),
    )
}

/// A purge target that could be a key: `url` and `prefix` are checked against this before the store
/// is asked, because a typo there is indistinguishable from a cache that happens to be empty.
fn looks_like_key(target: &str) -> bool {
    target.starts_with("http://") || target.starts_with("https://")
}

/// `POST /cache/purge` `{"url": "https://one.test/logo.png"}`,
/// `{"prefix": "https://one.test/img/"}`, `{"site": "one"}` or `{"all": true}` — drop stored
/// responses without waiting for them to expire, which is the whole point of deploying a new
/// version of an asset.
///
/// `url` and `prefix` are the key text the store kept (`scheme://host/path?query`, the same string
/// [`crate::proxy::Orbweb::cache_key_callback`] makes), because the store keys on its hash and a
/// hash cannot be asked "what did you store under `/img/`?".
///
/// `site` purges the named site's cache namespaces across listeners and configuration generations.
/// URL and prefix purges apply across all namespaces.
///
/// Nothing is refused here that the store would not accept: a target that matches nothing purges
/// zero entries and says so.
async fn purge_cache(
    State(state): State<Arc<AdminState>>,
    note: Note,
    Json(body): Json<PurgeBody>,
) -> Result<Response, ApiError> {
    let tail = note.tail();
    let Some(store) = crate::cache::handle() else {
        return Err(ApiError::Status(
            StatusCode::CONFLICT,
            "the response cache is off: `server.cache.max_bytes` is 0, so nothing is stored"
                .to_string(),
        ));
    };
    let mut retired_site = None;
    let (matcher, what) = match (body.url, body.prefix, body.site, body.all) {
        (Some(url), None, None, _) => {
            if !looks_like_key(&url) {
                return Err(not_a_key(&url));
            }
            let what = format!("url `{url}`");
            (
                Box::new(move |stored: &str, _: &str| stored == url)
                    as Box<dyn Fn(&str, &str) -> bool + Sync>,
                what,
            )
        }
        (None, Some(prefix), None, _) => {
            if !looks_like_key(&prefix) {
                return Err(not_a_key(&prefix));
            }
            let what = format!("prefix `{prefix}`");
            (
                Box::new(move |stored: &str, _: &str| stored.starts_with(prefix.as_str()))
                    as Box<dyn Fn(&str, &str) -> bool + Sync>,
                what,
            )
        }
        (None, None, Some(site), _) => {
            let snapshot = state.applier.runtime_snapshot();
            if !snapshot
                .tables()
                .iter()
                .any(|t| t.sites().iter().any(|s| *s.name == site))
            {
                // A deleted site can still have entries from an older generation.
                retired_site = Some(site.clone());
            }
            let what = format!("site `{site}`");
            let matcher = move |_: &str, tag: &str| crate::cache::tag_for_site(tag, &site);
            (
                Box::new(matcher) as Box<dyn Fn(&str, &str) -> bool + Sync>,
                what,
            )
        }
        // The deploy-everything case the other three cannot say without first asking `GET /status`
        // which sites this process answers for.
        (None, None, None, Some(true)) => (
            Box::new(|_: &str, _: &str| true) as Box<dyn Fn(&str, &str) -> bool + Sync>,
            "the whole cache".to_string(),
        ),
        _ => {
            return Err(ApiError::Status(
                StatusCode::UNPROCESSABLE_ENTITY,
                "give exactly one of `url` (one key), `prefix` (a subtree), `site` (every host \
                 that site answers) or `all` (everything this process stores), e.g. \
                 `{\"url\":\"https://one.test/logo.png\"}`"
                    .to_string(),
            ));
        }
    };
    let (count, freed) = store.purge_matching_scoped(&matcher);
    if count == 0
        && let Some(site) = retired_site
    {
        return Err(ApiError::Status(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("no site named `{site}` is being served or has cached entries"),
        ));
    }
    log::info!(
        "admin POST /cache/purge {what}: {count} entr{} purged, {freed} bytes freed{tail}",
        if count == 1 { "y" } else { "ies" }
    );
    Ok(Json(json!({
        "ok": true,
        "purged": count,
        "bytes_freed": freed,
        "entries_left": store.entry_count(),
        "bytes_held": store.bytes_held(),
    }))
    .into_response())
}

/// Find the file that defines `name`, and where in it the entry to replace is.
///
/// Membership is decided by parsing the file, not by matching text: a `name:` that appears inside
/// some other entry's body must not be mistaken for the definition. The locator's own error is
/// then worth reporting — it explains what is wrong with the file the entry really lives in.
///
/// Every file the running configuration reads is opened and parsed here, so it runs on the blocking
/// pool like the writes that follow it: a `GET /sites/{name}` against a configuration split across a
/// hundred fragments is not something the log stream should wait for.
async fn locate<S>(
    state: &Arc<AdminState>,
    what: &str,
    name: &str,
    holds: impl Fn(&str, &str) -> bool + Send + 'static,
    span_of: impl Fn(&str, &str) -> Result<S, String> + Send + 'static,
) -> Result<Option<(PathBuf, String, S, ConfigSnapshot)>, ApiError>
where
    S: Send + 'static,
{
    let applier = state.applier.clone();
    let what = what.to_string();
    let name = name.to_string();
    blocking(move || {
        let snapshot = applier.read_snapshot().map_err(ApiError::Io)?;
        let mut found: Option<(PathBuf, String, S)> = None;
        for (file, text) in &snapshot.files {
            if !holds(text, &name) {
                continue;
            }
            let span = span_of(text, &name)
                .map_err(|e| ApiError::Status(StatusCode::UNPROCESSABLE_ENTITY, e))?;
            if found.is_some() {
                return Err(ApiError::Status(
                    StatusCode::CONFLICT,
                    format!(
                        "{what} `{name}` is defined in more than one of the files the running \
                         configuration reads; edit it in the file directly"
                    ),
                ));
            }
            found = Some((file.clone(), text.clone(), span));
        }
        Ok(found.map(|(file, text, span)| (file, text, span, snapshot)))
    })
    .await
}

/// `404` with the files that were searched, because "no such site" and "the running configuration
/// reads a different directory than you think" look the same otherwise.
fn not_found(state: &Arc<AdminState>, what: &str, name: &str) -> ApiError {
    ApiError::Status(
        StatusCode::NOT_FOUND,
        format!(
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
fn defines_name(text: &str, name: &str, section: &str) -> bool {
    defined_names(text, section).is_some_and(|names| names.iter().any(|held| held == name))
}

/// Does this file's own `sites:` list carry an entry named `name`?
fn defines_site(text: &str, name: &str) -> bool {
    defines_name(text, name, "sites")
}

/// Which file an entry came from; `GET /sites/{name}` answers with it so a `PUT` can be checked
/// against the file the operator expected.
const HEADER_FILE: HeaderName = HeaderName::from_static("x-orbweb-file");

/// `POST /reload` — re-read the entry file, i.e. the same thing `SIGHUP` does.
async fn reload(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    note: Note,
) -> Result<Response, ApiError> {
    apply_config(
        &state,
        Write::Files,
        // No precondition on purpose: "apply what is on the disk" is what the operator asked for,
        // and there is no copy of the file the caller could have read stale.
        IfMatch::Any,
        "POST /reload",
        "POST /reload",
        &actor(&headers),
        note.text(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::{ApiError, Level, chosen_coding, line_level, log_level};
    use super::{
        Note, actor, bind_waiting, bind_waiting_unix, client_address, inject_principal, kept_lines,
        live, matches_token, note_text, served_over_https, stream_cursor, take_listener,
    };
    use axum::extract::Request;
    use axum::extract::connect_info::ConnectInfo;
    use std::sync::Arc;
    use std::time::Duration;

    /// A browser sends a cookie, a script sends a header: the 401 has to name both, or the cookie
    /// caller goes looking for a bearer token it was never asked to send.
    #[test]
    fn a_refused_caller_hears_both_credentials_it_might_have_sent() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse as _;

        let message = ApiError::Unauthorized.message();
        assert_eq!(message, super::UNAUTHORIZED);
        assert!(message.contains("Bearer"), "{message}");
        assert!(message.contains("session cookie"), "{message}");

        let response = ApiError::Unauthorized.into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response
                .headers()
                .get("www-authenticate")
                .map(|value| value.as_bytes()),
            Some(b"Bearer".as_ref())
        );
    }

    #[test]
    fn level_is_a_threshold_and_never_hides_an_unranked_line() {
        let error = "[2026-12-29T03:18:11+08:00 ERROR pingora_proxy] Fail to proxy";
        let warn = "[2026-12-29T03:20:40+08:00 WARN  orbweb::config] broad network";
        let info = "[2026-12-29T03:03:53+08:00 INFO  orbweb::reload] configuration applied";
        let access = "[2026-12-29 03:18:11 +0800] 1.2.3.4:5 - - \"GET / HTTP/1.1\" 200 12";
        let access_carried = "[2026-12-29T03:18:11+08:00 INFO  access] [2026-12-29 03:18:11 +0800] 1.2.3.4:5 - - \"GET / HTTP/1.1\" 200 12";
        assert_eq!(line_level(error), Some(3));
        assert_eq!(line_level(warn), Some(2));
        assert_eq!(line_level(info), Some(1));
        assert_eq!(
            line_level(access),
            None,
            "an access line read off the file has no level"
        );
        // The same request's line, carried by the logger instead, is prefixed with its own level --
        // which is why the threshold is scoped by kind and not read off the text alone.
        assert_eq!(line_level(access_carried), Some(1));
        // The slow-request copy carries the one standard prefix, so ranking it is ranking any
        // other line. The shape that made this parser look inside the brackets rather than read a
        // fixed position is still in the log -- an old file, or a line whose target came after a
        // level word -- and it still has to rank.
        assert_eq!(
            line_level(
                "[2026-12-29T03:18:11+08:00 WARN  slow] 127.0.0.1:1 - - \"GET /slow HTTP/1.1\" 200 5"
            ),
            Some(2)
        );
        assert_eq!(
            line_level("[WARN  slow] 127.0.0.1:1 - - \"GET /slow HTTP/1.1\" 200 5"),
            Some(2)
        );
        assert!(Level::Error.keeps("error", error));
        assert!(!Level::Error.keeps("error", warn));
        assert!(Level::Warn.keeps("error", error) && Level::Warn.keeps("error", warn));
        assert!(!Level::Warn.keeps("error", info));
        assert!(Level::Info.keeps("error", info));
        // The one line a filter must never eat is the one it cannot rank.
        assert!(Level::Error.keeps("error", access));
        assert!(Level::All.keeps("error", info));
        // ... and an access line is not the threshold's to filter, either shape it arrives in.
        assert!(Level::Error.keeps("access", access));
        assert!(Level::Error.keeps("access", access_carried));
        assert!(!Level::Error.keeps("error", info), "an INFO system line is");
    }

    /// 阈值作用在读到的整段上,裁在筛之后:先裁后筛的形状是「最新 20 行里只剩 2 条 ERROR,首屏就只给
    /// 2 行」,而环里明明还留着别的、`dropped` 也是 0,页面看着就像「这台机器只出过 2 条错」。
    #[test]
    fn the_level_threshold_acts_before_the_tail_is_trimmed() {
        let read: Vec<Arc<live::Line>> = (0..40)
            .map(|i| {
                let rank = if i % 10 == 0 { "ERROR" } else { "INFO" };
                Arc::new(live::Line {
                    seq: i + 1,
                    kind: live::ERROR,
                    text: format!("[2026-01-01 00:00:00 {rank} orbweb::x] line {i}"),
                })
            })
            .collect();
        // 整段里 4 条 ERROR(seq 1、11、21、31)。读满再筛,四条都在,顺序不变。
        let seqs: Vec<u64> = kept_lines(read.clone(), Level::Error, 20)
            .iter()
            .map(|line| line.seq)
            .collect();
        assert_eq!(seqs, vec![1, 11, 21, 31]);
        // `want` 仍然封顶:要 3 条给最新的 3 条。
        let capped: Vec<u64> = kept_lines(read.clone(), Level::Error, 3)
            .iter()
            .map(|line| line.seq)
            .collect();
        assert_eq!(capped, vec![11, 21, 31]);
        // 反过来,把读窗先裁到 20 再筛就只剩两条 —— 那正是 handler 不能再做的事。
        let trimmed_first: Vec<u64> = kept_lines(read[20..].to_vec(), Level::Error, 20)
            .iter()
            .map(|line| line.seq)
            .collect();
        assert_eq!(trimmed_first, vec![21, 31], "读窗裁在筛前面就会少给");
    }

    /// `kind=both` 的 `tail` 是**每种各这么多**:错误日志忙的时候,合并后一刀切会把访问行整批挤掉
    /// (`tmp/logs_check.sh` 的 `kind=both&tail=5` 就是这么先失败的)。
    #[test]
    fn the_stream_tail_counts_each_kind_on_its_own() {
        let line = |seq: u64, kind: &'static str| {
            Arc::new(live::Line {
                seq,
                kind,
                text: String::from("[2026-01-01 00:00:00 INFO orbweb::x] line"),
            })
        };
        let mixed: Vec<Arc<live::Line>> = (0..6)
            .flat_map(|i| [line(i * 2 + 1, live::ERROR), line(i * 2 + 2, live::ACCESS)])
            .collect();
        let kept: Vec<(u64, &str)> = kept_lines(mixed, Level::All, 2)
            .iter()
            .map(|line| (line.seq, line.kind))
            .collect();
        assert_eq!(
            kept,
            vec![
                (9, live::ERROR),
                (10, live::ACCESS),
                (11, live::ERROR),
                (12, live::ACCESS)
            ],
            "每种各留最新 2 条,顺序不变"
        );
    }

    #[test]
    fn a_typo_in_level_is_a_422_rather_than_a_silence() {
        assert!(matches!(log_level(None), Ok(Level::All)));
        assert!(matches!(log_level(Some("warn")), Ok(Level::Warn)));
        let Err(ApiError::Status(status, message)) = log_level(Some("worn")) else {
            panic!("a level that names none must be refused, not ignored");
        };
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert!(
            message.contains("`worn` is not a level"),
            "the answer has to name the value it rejected: {message}"
        );
    }

    #[test]
    fn the_page_compresses_for_clients_that_can_read_it() {
        // The smaller of the two codings wins when the client can take both; a client that asked
        // for nothing gets the bytes as they are. `q=` is not parsed -- every browser sends the
        // list without it, and the ordering below is the ordering they get.
        assert_eq!(
            chosen_coding(Some("gzip, br, zstd")).map(|c| c.name),
            Some("br")
        );
        assert_eq!(
            chosen_coding(Some("gzip, deflate")).map(|c| c.name),
            Some("gzip")
        );
        assert_eq!(chosen_coding(Some("*")).map(|c| c.name), Some("br"));
        assert_eq!(chosen_coding(Some("identity")).map(|c| c.name), None);
        assert_eq!(chosen_coding(None).map(|c| c.name), None);
        let text = "orbweb ".repeat(4096);
        let body = super::gzip_bytes(text.as_bytes()).expect("gzip always encodes");
        let mut back = String::new();
        std::io::Read::read_to_string(
            &mut flate2::read::GzDecoder::new(body.as_slice()),
            &mut back,
        )
        .expect("what we hand out decodes");
        assert_eq!(back, text);
        let body = super::brotli_bytes(text.as_bytes()).expect("brotli always encodes");
        let mut back = Vec::new();
        std::io::Read::read_to_end(
            &mut brotli::Decompressor::new(body.as_slice(), 4096),
            &mut back,
        )
        .expect("what we hand out decodes");
        assert_eq!(back, text.as_bytes());
        assert!(
            body.len() < text.len() / 10,
            "a repetitive body must shrink"
        );
    }

    #[test]
    fn cursor_reset_never_filters_a_new_process_by_an_old_sequence() {
        assert_eq!(stream_cursor(Some("gen:12"), "gen", 20), (Some(12), false));
        assert_eq!(stream_cursor(Some("12"), "gen", 20), (None, true));
        assert_eq!(stream_cursor(Some("old:12"), "gen", 20), (None, true));
        assert_eq!(stream_cursor(Some("gen:21"), "gen", 20), (None, true));
        assert_eq!(stream_cursor(None, "gen", 20), (None, false));
    }

    #[test]
    fn unix_socket_does_not_treat_a_synthetic_loopback_as_a_trusted_proxy() {
        let real_ip = crate::access::RealIp::compile(&["127.0.0.1".to_string()]).unwrap();
        let req = Request::builder()
            .header("x-forwarded-for", "203.0.113.8")
            .header("x-forwarded-proto", "https")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            client_address(&req, &real_ip),
            "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
        );
        assert!(!served_over_https(&req, &real_ip));
    }

    #[test]
    fn supplied_actor_cannot_replace_the_authenticated_principal() {
        let mut req = Request::builder()
            .header("x-orbweb-actor", "forged")
            .body(axum::body::Body::empty())
            .unwrap();
        inject_principal(&mut req, "actual-account");
        assert_eq!(actor(req.headers()), "actual-account");
        assert_eq!(
            req.extensions().get::<super::DeclaredActor>().unwrap().0,
            "forged"
        );
    }

    #[test]
    fn a_note_is_decoded_flattened_and_cut_to_the_limit() {
        // What the page sends: `encodeURIComponent(text)`.
        assert_eq!(
            note_text(b"%E6%9B%BF%E7%94%B2%E7%AB%99%E7%82%B9%E6%8D%A2%E5%8F%91%E7%89%88")
                .as_deref(),
            Some("替甲站点换发版")
        );
        // A note that arrives raw, as a `curl -H` would send it, is still a note.
        assert_eq!(note_text("回滚".as_bytes()).as_deref(), Some("回滚"));
        // A newline would forge a second audit line out of one write, so it becomes a space.
        assert_eq!(note_text(b"one%0Atwo").as_deref(), Some("one two"));
        assert_eq!(note_text(b"one\r\ntwo").as_deref(), Some("one  two"));
        // Whitespace only is the same as no header at all: nothing gets appended.
        assert_eq!(note_text(b"%0A%20%09").as_deref(), None);
        // The limit counts characters, so cutting cannot end the line inside a UTF-8 sequence.
        let cut = note_text("证".repeat(260).as_bytes()).expect("a long note is still a note");
        assert_eq!(cut, "证".repeat(200));
        // And what rides on the log line is the sentence's tail, quoted, with one space in front.
        assert_eq!(
            Note(Some(cut)).tail(),
            format!(" note=\"{}\"", "证".repeat(200))
        );
        assert_eq!(Note(None).tail(), "");
    }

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

    /// 管理口由 supervisor 持有的时候要**用它**:再 bind 一次就是与递进来的那一发抢端口,
    /// 永远 `EADDRINUSE`,`bind_waiting` 会一直等到预算用尽 —— 于是重启那一段里管理页吃 502。
    /// 这里自己占住端口扮演 supervisor,把它的 fd 递出去,断言服的是那一发而不是新 bind 的。
    #[tokio::test]
    async fn an_inherited_descriptor_is_served_instead_of_binding_again() {
        let holder = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let listen = holder.local_addr().expect("addr").to_string();
        // 与 `socket_activation::collect()` 同一件事:递进来的 fd 必须是非阻塞的,否则 tokio
        // 会挂在 accept 里。然后所有权跟着 fd 走,`holder` 到这里就没了。
        holder
            .set_nonblocking(true)
            .expect("the fixture socket takes non-blocking mode");
        let raw = std::os::fd::IntoRawFd::into_raw_fd(holder);
        let mut extra = vec![crate::socket_activation::Inherited {
            fd: raw,
            addr: listen.parse().expect("addr"),
            name: Some("admin".to_string()),
        }];
        let claimed = crate::socket_activation::claim(&mut extra, &listen).expect("管理口那一发");
        assert!(extra.is_empty(), "认领不许顺带走别的一发");

        let (_tx, mut rx) = tokio::sync::watch::channel(false);
        let listener = take_listener(
            &listen,
            Some(claimed.fd),
            Duration::from_millis(200),
            &mut rx,
        )
        .await
        .expect("递进来的那一发就是监听口");
        assert_eq!(
            listener.local_addr().expect("local addr").to_string(),
            listen,
            "服的必须是递进来的那个口"
        );
        // 端口还占着:走 bind 那条路拿不到东西。不补这一句,上面那段什么都没证 —— 两条路都会
        // 给出一个能用的口,就分不出「用了递来的」和「又 bind 了一个」。
        assert!(
            take_listener(&listen, None, Duration::from_millis(200), &mut rx)
                .await
                .is_none(),
            "同一个端口再 bind 一次必须失败,这就是不认领会有的样子"
        );
    }

    /// A path for the admin socket tests, unique per test so they cannot collide.
    fn admin_sock_path(what: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("orbweb-admin-sock-{}-{what}", std::process::id()))
    }

    #[tokio::test]
    async fn a_socket_held_by_the_retired_process_is_taken_when_it_lets_go() {
        // `listen: unix:/path` is often the only admin address there is, and during a binary upgrade
        // the old process holds that name until it exits. Refusing on the spot would leave the new
        // process with no management API at all, permanently, over a wait of a few seconds.
        let path = admin_sock_path("held");
        let _ = std::fs::remove_file(&path);
        let holder = std::os::unix::net::UnixListener::bind(&path).expect("a free path");
        let (_tx, mut rx) = tokio::sync::watch::channel(false);
        let releasing = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(holder);
        });
        let bound = bind_waiting_unix(&path, Duration::from_secs(5), &mut rx)
            .await
            .expect("the path comes free while we wait");
        assert!(
            bound.local_addr().is_ok(),
            "the wait should end in a listener"
        );
        releasing.await.expect("the holder let go");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_stale_socket_file_is_removed_rather_than_refused() {
        // What a crash leaves behind: the name exists and nothing answers, so `bind()` fails with the
        // same error a live listener gives. `std`'s listener is used because it certainly does not
        // remove the name on drop -- that leftover is the case under test.
        let path = admin_sock_path("stale");
        let _ = std::fs::remove_file(&path);
        drop(std::os::unix::net::UnixListener::bind(&path).expect("a free path"));
        assert!(path.exists(), "std leaves the name behind");
        let (_tx, mut rx) = tokio::sync::watch::channel(false);
        let bound = bind_waiting_unix(&path, Duration::from_secs(5), &mut rx)
            .await
            .expect("a leftover file is not a reason to refuse");
        assert!(bound.local_addr().is_ok(), "the path is ours now");
        let _ = std::fs::remove_file(&path);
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
    fn bearer_password_must_match_exactly() {
        assert!(matches_token("Bearer secret", "secret"));
        assert!(!matches_token("Bearer secret", "secret2"));
        assert!(!matches_token("Bearer ecret", "secret"));
        // The scheme is case sensitive, and a bare token is not accepted.
        assert!(!matches_token("bearer secret", "secret"));
        assert!(!matches_token("secret", "secret"));
        assert!(!matches_token("Basic secret", "secret"));
    }

    fn real_ip(entries: &[&str]) -> crate::access::RealIp {
        crate::access::RealIp::compile(
            &entries
                .iter()
                .map(|entry| entry.to_string())
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }

    /// One request as it arrives from `peer`, with whatever headers a proxy in front of us wrote.
    fn request(peer: &str, headers: &[(&str, &str)]) -> Request {
        use axum::body::Body;
        // Not `format!("{peer}:43210")`: an IPv6 peer needs brackets, and `::ffff:127.0.0.1:43210`
        // is not an address.
        let peer: std::net::IpAddr = peer.parse().unwrap();
        let peer = std::net::SocketAddr::new(peer, 43210);
        let mut builder = Request::builder().extension(ConnectInfo(peer));
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(Body::empty()).unwrap()
    }

    /// `Secure` is a claim about the transport, so only a front in `real_ip_from` may make it: the
    /// plain admin port takes `X-Forwarded-Proto` from whoever connects, and a cookie the browser
    /// will not send back over http is worse than no attribute at all.
    #[test]
    fn only_a_trusted_front_can_make_the_cookie_secure() {
        let real_ip = real_ip(&["127.0.0.0/8"]);
        let https = [("x-forwarded-proto", "https")];
        assert!(served_over_https(&request("127.0.0.1", &https), &real_ip));
        assert!(!served_over_https(
            &request("127.0.0.1", &[("x-forwarded-proto", "HTTP")]),
            &real_ip
        ));
        assert!(!served_over_https(&request("127.0.0.1", &[]), &real_ip));
        assert!(
            !served_over_https(&request("203.0.113.9", &https), &real_ip),
            "an address outside `real_ip_from` does not get to write the transport"
        );
        // A dual-stack listener hands the front's IPv4 connection over as `::ffff:127.0.0.1`, and
        // that is the same peer as far as `real_ip_from` is concerned.
        assert!(served_over_https(
            &request("::ffff:127.0.0.1", &https),
            &real_ip
        ));
        // A chain: each proxy appends what it saw, so the last value is the front nearest the
        // client's browser -- which for a front that is orbweb's own site is the TLS hop.
        assert!(served_over_https(
            &request("127.0.0.1", &[("x-forwarded-proto", "http, https")]),
            &real_ip
        ));
        assert!(!served_over_https(
            &request("127.0.0.1", &[("x-forwarded-proto", "https, http")]),
            &real_ip
        ));
    }

    /// The login throttle and the log line ask the same question the `access:` rules and the
    /// rate-limit keys ask, so they get the same answer -- including the `::ffff:` un-mapping, which
    /// is how a front that is orbweb's own TLS site on `[::]:443` arrives. Getting this wrong puts
    /// every browser in the company in one login-failure bucket.
    #[test]
    fn the_client_is_the_one_the_shared_walk_names() {
        let real_ip = real_ip(&["127.0.0.0/8"]);
        assert_eq!(
            client_address(
                &request("127.0.0.1", &[("x-forwarded-for", "203.0.113.9")]),
                &real_ip
            ),
            "203.0.113.9".parse::<std::net::IpAddr>().unwrap()
        );
        // The rightmost untrusted hop: a front appends itself, and anything to the left of an
        // untrusted address is a claim nobody verified.
        assert_eq!(
            client_address(
                &request(
                    "127.0.0.1",
                    &[("x-forwarded-for", "198.51.100.7, 203.0.113.9, 127.0.0.1")]
                ),
                &real_ip
            ),
            "203.0.113.9".parse::<std::net::IpAddr>().unwrap()
        );
        assert_eq!(
            client_address(
                &request(
                    "::ffff:127.0.0.1",
                    &[("x-forwarded-for", "::ffff:203.0.113.9")]
                ),
                &real_ip
            ),
            "203.0.113.9".parse::<std::net::IpAddr>().unwrap(),
            "a front behind a dual-stack listener still names its client"
        );
        // Nobody trusted in the way: the peer is the client, header or no header.
        assert_eq!(
            client_address(
                &request("203.0.113.7", &[("x-forwarded-for", "10.0.0.9")]),
                &real_ip
            ),
            "203.0.113.7".parse::<std::net::IpAddr>().unwrap()
        );
    }
}

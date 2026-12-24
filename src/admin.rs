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
use std::time::Instant;

use async_trait::async_trait;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use ipnet::IpNet;
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;
use serde::Deserialize;
use serde_json::json;
use serde_yaml_ng::Value as Yaml;
use tokio::net::{TcpListener, UnixListener};

use crate::acme::Acme;
use crate::config::{AdminConfig, AdminRole, ServerEntry};
use crate::edit;
use crate::limits::Limiters;
use crate::metrics;
use crate::pool::Pools;
use crate::reload::{Applier, EditError, Reject, Source};
use crate::tls::CertStore;

/// Who changed the configuration, from `X-Orbweb-Actor`; the audit log is near useless without it.
const ACTOR_HEADER: &str = "x-orbweb-actor";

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
    /// True when the listener is a unix socket: there is no peer address, so `allow` is not
    /// consulted and the socket's own mode is the access control.
    socket: bool,
    started: Instant,
}

/// The service pingora supervises.
pub struct AdminService {
    listen: String,
    state: Arc<AdminState>,
}

impl AdminService {
    pub fn new(
        cfg: &AdminConfig,
        applier: Arc<Applier>,
        pools: Arc<Pools>,
        certs: Arc<CertStore>,
        acme: Option<Arc<Acme>>,
        limits: Arc<Limiters>,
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
        AdminService {
            listen: cfg.listen.clone(),
            state: Arc::new(AdminState {
                applier,
                pools,
                certs,
                acme,
                limits,
                creds,
                allow,
                socket: cfg.listen.starts_with("unix:"),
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
        let listener = match TcpListener::bind(&self.listen).await {
            Ok(listener) => listener,
            // A management port we cannot bind must not take the proxy down with it.
            Err(e) => {
                log::error!("admin: cannot bind {}: {e}", self.listen);
                return;
            }
        };
        log::info!(
            "admin api on http://{} ({}; sources: {})",
            self.listen,
            self.creds_note(),
            self.allow_note()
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
        .route("/sites/{name}", get(get_site).put(put_site))
        .route("/upstreams/{name}/servers", put(put_servers))
        .route("/cache/purge", post(purge_cache))
        .route("/certs", get(list_certs))
        .route("/certs/issue", post(issue_cert))
        .route("/log/level", get(get_log_level).put(put_log_level))
        // A scrape is a monitor too, but one that reads which sites and backends exist, so it is
        // not open the way `/healthz` is: metrics should not face the public internet.
        .route("/metrics", get(scrape))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authenticate,
        ));
    // Liveness stays open so a monitor does not need the token.
    Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/readyz", get(readyz))
        .merge(api)
        .with_state(state)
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

/// `{"error": "..."}` with a status.
fn err(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// The `ETag` for a configuration version, quoted as the spec wants.
fn etag(version: u64) -> String {
    format!("\"{version}\"")
}

/// Source address, then credential, then whether that credential may write.
///
/// In that order on purpose: an address that is not in `server.admin.allow` gets the same flat
/// refusal whether or not a token is configured, so a scan from an unlisted host does not learn that
/// there is an API behind the port, let alone which token fits.
async fn authenticate(
    State(state): State<Arc<AdminState>>,
    mut req: Request,
    next: Next,
) -> Response {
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
    let (who, role) = if state.creds.is_empty() {
        // No credentials configured: the port itself is the access control, as documented.
        ("anonymous".to_string(), AdminRole::Admin)
    } else {
        let given = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        match state
            .creds
            .iter()
            .find(|cred| matches_token(given, &cred.token))
        {
            Some(cred) => (cred.name.clone(), cred.role),
            None => {
                return (
                    StatusCode::UNAUTHORIZED,
                    [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
                    "missing or wrong bearer token\n",
                )
                    .into_response();
            }
        }
    };
    // A read-only credential is authenticated, so the answer is 403 and not 401: what it lacks is
    // permission, not proof.
    if role == AdminRole::Viewer && !matches!(req.method(), &Method::GET | &Method::HEAD) {
        return err(
            StatusCode::FORBIDDEN,
            &format!(
                "`{who}` is a read-only credential (role: viewer); this needs a token whose role is \
                 admin"
            ),
        );
    }
    // What the audit log records when the caller does not say who it is: the credential's configured
    // `name`, so a shared CI token's writes are still attributable to the job that holds it.
    if !req.headers().contains_key(ACTOR_HEADER) {
        if let Ok(value) = HeaderValue::from_str(&who) {
            req.headers_mut().insert(ACTOR_HEADER, value);
        }
    }
    next.run(req).await
}

/// Compare without a short-circuiting byte loop: a wrong token then leaks only its length.
fn matches_token(header_value: &str, token: &str) -> bool {
    let Some(given) = header_value.strip_prefix("Bearer ").map(str::as_bytes) else {
        return false;
    };
    let want = token.as_bytes();
    if given.len() != want.len() {
        return false;
    }
    given
        .iter()
        .zip(want)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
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
    let doc: Yaml = match serde_yaml_ng::from_str(&body) {
        Ok(doc) => doc,
        Err(e) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!("the body is not a YAML document: {e}"),
            );
        }
    };
    // Accept a bare mapping (`name: …`) or the one-item list `GET /sites/{name}` returns, so the
    // text a client read is the text it can write back.
    let site = match &doc {
        Yaml::Mapping(map) => Yaml::Mapping(map.clone()),
        Yaml::Sequence(items) if items.len() == 1 => items[0].clone(),
        Yaml::Sequence(items) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!(
                    "the body is {} sites; PUT /sites/{{name}} takes one, PUT /config takes the file",
                    items.len()
                ),
            );
        }
        _ => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "the body must be a site mapping (`name: …`) or a list holding exactly one",
            );
        }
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
    let block = edit::site_block(&site, span.item_indent, span.anchor.as_deref());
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
}

/// `POST /cache/purge` `{"url": "https://one.test/logo.png"}` or
/// `{"prefix": "https://one.test/img/"}` — drop stored responses without waiting for them to
/// expire, which is the whole point of deploying a new version of a static asset.
///
/// The target is the URL the key was built from (`scheme://host/path?query`, the same string
/// [`crate::proxy::Orbweb::cache_key_callback`] makes), because the store keys on its hash and a
/// hash cannot be asked "what did you store under `/img/`?". Nothing is refused here that the
/// store would not accept: a target that matches nothing purges zero entries and says so.
async fn purge_cache(Json(body): Json<PurgeBody>) -> Response {
    let Some(store) = crate::cache::handle() else {
        return err(
            StatusCode::CONFLICT,
            "the response cache is off: `server.cache.max_bytes` is 0, so nothing is stored",
        );
    };
    let (target, prefix) = match (body.url, body.prefix) {
        (Some(url), None) => (url, false),
        (None, Some(prefix)) => (prefix, true),
        (Some(_), Some(_)) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "give `url` or `prefix`, not both: one is an exact key, the other a subtree",
            );
        }
        (None, None) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "one of `{\"url\":\"https://one.test/logo.png\"}` or \
                 `{\"prefix\":\"https://one.test/img/\"}`",
            );
        }
    };
    // A target that cannot be a key would report "purged 0" for a request that was simply wrong.
    if !(target.starts_with("http://") || target.starts_with("https://")) {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!(
                "`{target}` has to start with `http://` or `https://`: a cache key is built from \
                 the scheme, host and path of the request that stored it"
            ),
        );
    }
    let (count, freed) = store.purge(&target, prefix);
    log::info!(
        "admin POST /cache/purge: {count} entr{} purged, {freed} bytes freed",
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
    use super::matches_token;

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
}

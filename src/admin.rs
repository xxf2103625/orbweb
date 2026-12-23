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

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;

use crate::config::AdminConfig;
use crate::pool::Pools;
use crate::reload::{Applier, Reject, Source};

/// Who changed the configuration, from `X-Orbweb-Actor`; the audit log is near useless without it.
const ACTOR_HEADER: &str = "x-orbweb-actor";

struct AdminState {
    applier: Arc<Applier>,
    pools: Arc<Pools>,
    token: Option<String>,
    started: Instant,
}

/// The service pingora supervises.
pub struct AdminService {
    listen: String,
    state: Arc<AdminState>,
}

impl AdminService {
    pub fn new(cfg: &AdminConfig, applier: Arc<Applier>, pools: Arc<Pools>) -> Self {
        AdminService {
            listen: cfg.listen.clone(),
            state: Arc::new(AdminState {
                applier,
                pools,
                token: cfg.token.clone(),
                started: Instant::now(),
            }),
        }
    }
}

#[async_trait]
impl BackgroundService for AdminService {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let listener = match TcpListener::bind(&self.listen).await {
            Ok(listener) => listener,
            // A management port we cannot bind must not take the proxy down with it.
            Err(e) => {
                log::error!("admin: cannot bind {}: {e}", self.listen);
                return;
            }
        };
        log::info!(
            "admin api on http://{} ({})",
            self.listen,
            if self.state.token.is_some() {
                "bearer token required"
            } else {
                "no token configured"
            }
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
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authenticate,
        ));
    // Liveness stays open so a monitor does not need the token.
    Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .merge(api)
        .with_state(state)
}

/// `{"error": "..."}` with a status.
fn err(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// The `ETag` for a configuration version, quoted as the spec wants.
fn etag(version: u64) -> String {
    format!("\"{version}\"")
}

/// Every endpoint except `/healthz` needs `Authorization: Bearer <token>`, when a token is set.
async fn authenticate(State(state): State<Arc<AdminState>>, req: Request, next: Next) -> Response {
    let Some(token) = &state.token else {
        return next.run(req).await;
    };
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if matches_token(given, token) {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
            "missing or wrong bearer token\n",
        )
            .into_response()
    }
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

fn actor(headers: &HeaderMap) -> String {
    headers
        .get(ACTOR_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| "admin".to_string())
}

/// `GET /status` — what is running, and which backends are currently marked down.
async fn status(State(state): State<Arc<AdminState>>) -> Response {
    let sites = state
        .applier
        .sites()
        .into_iter()
        .map(|(listen, sites)| json!({ "listen": listen, "sites": sites }))
        .collect::<Vec<_>>();
    Json(json!({
        "version": state.applier.version(),
        "pid": std::process::id(),
        "uptime_secs": state.started.elapsed().as_secs(),
        "config": state.applier.path().display().to_string(),
        "listeners": sites,
        "upstreams": state.pools.status(),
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
    let current = state.applier.version();
    let given = headers
        .get(header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(str::trim);
    match given {
        // `*` means "I know the file may have moved, write it anyway".
        Some("*") => {}
        Some(value) if value.trim_matches('"') == current.to_string() => {}
        Some(_) | None => {
            return err(
                StatusCode::PRECONDITION_FAILED,
                &format!(
                    "PUT /config needs `If-Match` with the current version (now {current}); \
                     GET /config first, or send `If-Match: *` to overwrite regardless"
                ),
            );
        }
    }
    apply(&state, Source::Text(&body), "PUT /config", &actor(&headers))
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

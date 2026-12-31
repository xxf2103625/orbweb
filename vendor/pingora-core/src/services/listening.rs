// Copyright 2026 Cloudflare, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The listening service
//!
//! A [Service] (listening service) responds to incoming requests on its endpoints.
//! Each [Service] can be configured with custom application logic (e.g. an `HTTPProxy`) and one or
//! more endpoints to listen to.

use crate::apps::ServerApp;
use crate::listeners::tls::TlsSettings;
#[cfg(feature = "connection_filter")]
use crate::listeners::AcceptAllFilter;
use crate::listeners::{
    ConnectionFilter, ListenerConfig, Listeners, ServerAddress, TcpSocketOptions, TransportStack,
};
use crate::protocols::Stream;
#[cfg(unix)]
use crate::server::ListenFds;
use crate::server::{RuntimeOpts, ShutdownWatch};
use crate::services::Service as ServiceTrait;

use async_trait::async_trait;
use log::{debug, error, info, warn};
use pingora_error::Result;
use pingora_runtime::current_handle;
use pingora_timeout::timeout;
use std::fs::Permissions;
use std::sync::Arc;

// Handshake failures are weather, not faults, and they are weather a client makes on demand, so the
// per-event line is `debug` and one warning per minute per phase carries the count: see
// [`crate::utils::log_window`].

/// Override the runtime options used to run a listening service.
pub type RuntimeOptsOverride = Arc<dyn Fn(&RuntimeOpts) -> Option<RuntimeOpts> + Send + Sync>;

/// The type of service that is associated with a list of listening endpoints and a particular application
pub struct Service<A> {
    name: String,
    listeners: Listeners,
    app_logic: Option<A>,
    /// The number of preferred threads. `None` to follow global setting.
    pub threads: Option<usize>,
    runtime_opts_override: Option<RuntimeOptsOverride>,
    #[cfg(feature = "connection_filter")]
    connection_filter: Arc<dyn ConnectionFilter>,
}

impl<A> Service<A> {
    /// Create a new [`Service`] with the given application (see [`crate::apps`]).
    pub fn new(name: String, app_logic: A) -> Self {
        Service {
            name,
            listeners: Listeners::new(),
            app_logic: Some(app_logic),
            threads: None,
            runtime_opts_override: None,
            #[cfg(feature = "connection_filter")]
            connection_filter: Arc::new(AcceptAllFilter),
        }
    }

    /// Create a new [`Service`] with the given application (see [`crate::apps`]) and the given
    /// [`Listeners`].
    pub fn with_listeners(name: String, listeners: Listeners, app_logic: A) -> Self {
        Service {
            name,
            listeners,
            app_logic: Some(app_logic),
            threads: None,
            runtime_opts_override: None,
            #[cfg(feature = "connection_filter")]
            connection_filter: Arc::new(AcceptAllFilter),
        }
    }

    /// Set a runtime options override for this service.
    ///
    /// Returning [`None`] from the override uses the global runtime options.
    pub fn set_runtime_opts_override(&mut self, override_fn: RuntimeOptsOverride) {
        self.runtime_opts_override = Some(override_fn);
    }

    /// Set a custom connection filter for this service.
    ///
    /// The connection filter will be applied to all incoming connections
    /// on all endpoints of this service. Connections that don't pass the
    /// filter will be dropped immediately at the TCP level, before TLS
    /// handshake or any HTTP processing.
    ///
    /// # Feature Flag
    ///
    /// This method requires the `connection_filter` feature to be enabled.
    /// When the feature is disabled, this method is a no-op.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use std::sync::Arc;
    /// # use pingora_core::listeners::{ConnectionFilter, AcceptAllFilter};
    /// # struct MyService;
    /// # impl MyService {
    /// #   fn new() -> Self { MyService }
    /// # }
    /// let mut service = MyService::new();
    /// let filter = Arc::new(AcceptAllFilter);
    /// service.set_connection_filter(filter);
    /// ```
    #[cfg(feature = "connection_filter")]
    pub fn set_connection_filter(&mut self, filter: Arc<dyn ConnectionFilter>) {
        self.connection_filter = filter.clone();
        self.listeners.set_connection_filter(filter);
    }

    #[cfg(not(feature = "connection_filter"))]
    pub fn set_connection_filter(&mut self, _filter: Arc<dyn ConnectionFilter>) {}

    /// Get the [`Listeners`], mostly to add more endpoints.
    pub fn endpoints(&mut self) -> &mut Listeners {
        &mut self.listeners
    }

    // the follow add* function has no effect if the server is already started

    /// Add a TCP listening endpoint with the given address (e.g., `127.0.0.1:8000`).
    pub fn add_tcp(&mut self, addr: &str) {
        self.listeners.add_tcp(addr);
    }

    /// Add a listening endpoint configured by a [`ListenerConfig`].
    pub fn add_listener(&mut self, endpoint: ListenerConfig) {
        self.listeners.add_listener(endpoint);
    }

    /// Add a TCP listening endpoint with the given [`TcpSocketOptions`].
    pub fn add_tcp_with_settings(&mut self, addr: &str, sock_opt: TcpSocketOptions) {
        self.listeners.add_tcp_with_settings(addr, sock_opt);
    }

    /// Add a Unix domain socket listening endpoint with the given path.
    ///
    /// Optionally take a permission of the socket file. The default is read and write access for
    /// everyone (0o666).
    #[cfg(unix)]
    pub fn add_uds(&mut self, addr: &str, perm: Option<Permissions>) {
        self.listeners.add_uds(addr, perm);
    }

    /// Add a TLS listening endpoint with the given certificate and key paths.
    pub fn add_tls(&mut self, addr: &str, cert_path: &str, key_path: &str) -> Result<()> {
        self.listeners.add_tls(addr, cert_path, key_path)
    }

    /// Add a TLS listening endpoint with the given [`TlsSettings`] and [`TcpSocketOptions`].
    pub fn add_tls_with_settings(
        &mut self,
        addr: &str,
        sock_opt: Option<TcpSocketOptions>,
        settings: TlsSettings,
    ) {
        self.listeners
            .add_tls_with_settings(addr, sock_opt, settings)
    }

    /// Add an endpoint according to the given [`ServerAddress`]
    pub fn add_address(&mut self, addr: ServerAddress) {
        self.listeners.add_address(addr);
    }

    /// Get a reference to the application inside this service
    pub fn app_logic(&self) -> Option<&A> {
        self.app_logic.as_ref()
    }

    /// Get a mutable reference to the application inside this service
    pub fn app_logic_mut(&mut self) -> Option<&mut A> {
        self.app_logic.as_mut()
    }
}

/// When the last connection was accepted, as whole milliseconds since [`ACCEPT_ORIGIN`], plus one
/// (zero means "never accepted").
static LAST_ACCEPT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ACCEPT_ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn accept_clock() -> std::time::Instant {
    *ACCEPT_ORIGIN.get_or_init(std::time::Instant::now)
}

fn note_accept() {
    LAST_ACCEPT_MS.store(
        accept_clock().elapsed().as_millis() as u64 + 1,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Milliseconds since the last connection was accepted, or `None` if none ever was.
///
/// A host that gates its shutdown grace period needs this. A connection accepted just before the
/// shutdown broadcast is already this process's to serve, but it only becomes visible to a
/// *request* counter once its first request has been parsed -- so a gate asked at the moment of the
/// broadcast answers "nothing outstanding" and the connection is cut while still being set up.
pub fn millis_since_last_accept() -> Option<u64> {
    let stamp = LAST_ACCEPT_MS.load(std::sync::atomic::Ordering::Relaxed);
    (stamp > 0).then(|| accept_clock().elapsed().as_millis() as u64 - (stamp - 1))
}

impl<A: ServerApp + Send + Sync + 'static> Service<A> {
    pub async fn handle_event(event: Stream, app_logic: Arc<A>, shutdown: ShutdownWatch) {
        debug!("new event!");
        let mut reuse_event = app_logic.process_new(event, &shutdown).await;
        while let Some(event) = reuse_event {
            // TODO: with no steal runtime, consider spawn() the next event on
            // another thread for more evenly load balancing
            debug!("new reusable event!");
            reuse_event = app_logic.process_new(event, &shutdown).await;
        }
    }

    async fn run_endpoint(
        app_logic: Arc<A>,
        mut stack: TransportStack,
        mut shutdown: ShutdownWatch,
    ) {
        // Which port this endpoint serves: the same string `Shutting down {}` below writes. A peer
        // that dies in the handshake has no request to name -- no SNI acted on, no Host, no path --
        // so on a box that listens on more than one port the port *is* the location, and it belongs
        // in the window key as much as in the line: keyed without it, three ports share one line a
        // minute and that line names whichever port opened the window, while the other two being
        // scanned ride along inside `(+N more)`. Keyed with it the ceiling is one line per phase per
        // port per minute, still a constant under any flood.
        //
        // `Arc<str>` because the task needs `'static` and `stack` does not outlive it: the clone per
        // accepted connection is a refcount bump, not an allocation.
        let endpoint: Arc<str> = stack.as_str().into();
        // the accept loop, until the system is shutting down
        loop {
            // `biased`, shutdown branch first. Polled fairly (the default), two ready branches are
            // chosen at random, so the loop can take one more connection at the very moment it has
            // decided to stop serving -- a connection it then throws away when its runtime leaves
            // (docs/16 §9 of the downstream project). With the branches ordered the broadcast wins
            // every time, and the listener cannot starve it either: `watch::changed()` is Pending
            // until a version is actually published, so polling it first costs nothing.
            let new_io = tokio::select! {
                biased;
                shutdown_signal = shutdown.changed() => {
                    match shutdown_signal {
                        Ok(()) => {
                            if !*shutdown.borrow() {
                                // happen in the initial read
                                continue;
                            }
                            info!("Shutting down {}", stack.as_str());
                            break;
                        }
                        Err(e) => {
                            error!("shutdown_signal error {e}");
                            break;
                        }
                    }
                }
                new_io = stack.accept() => new_io,
            };
            match new_io {
                Ok(io) => {
                    note_accept();
                    let app = app_logic.clone();
                    let shutdown = shutdown.clone();
                    let endpoint = Arc::clone(&endpoint);
                    current_handle().spawn(async move {
                        let peer_addr = io.peer_addr();
                        match timeout(app.handshake_timeout(), io.handshake()).await {
                            Ok(handshake) => {
                                match handshake {
                                    Ok(io) => Self::handle_event(io, app, shutdown).await,
                                    Err(e) => {
                                        // TODO: Maybe IOApp trait needs a fn to handle/filter out this error
                                        //
                                        // A peer that never finished the handshake is a scanner, a
                                        // port probe or a client that gave up: the server did
                                        // nothing wrong, so this is a warning, not an error. nginx
                                        // logs the same class at `info` (`client closed connection
                                        // while SSL handshaking`), where the default threshold
                                        // drops it entirely. `Accept() failed` below stays an
                                        // error: that one is ours.
                                        // Per event: `debug`, which production does not even
                                        // evaluate, and which an operator who asks for it gets in
                                        // full, address included. Per window: one warning for the
                                        // phase this failure belongs to, so a scan across a
                                        // thousand addresses still writes one line a minute.
                                        // Both halves of the identity, in the order a reader wants
                                        // them: which port, then who. `from <addr>` stays where it
                                        // was so a grep for that phrase still lands.
                                        let line = match peer_addr {
                                            Some(addr) => format!(
                                                "Downstream handshake error on {endpoint} from {addr}: {e}"
                                            ),
                                            None => format!(
                                                "Downstream handshake error on {endpoint}: {e}"
                                            ),
                                        };
                                        debug!("{line}");
                                        let phase = if line.contains("after the certificate callback")
                                        {
                                            "after"
                                        } else {
                                            "before"
                                        };
                                        if let Some(note) = crate::utils::log_window::note(&format!(
                                            "tls:{phase}:{endpoint}"
                                        )) {
                                            warn!("{line}{note}");
                                        }
                                    }
                                }
                            }
                            Err(_) => {
                                // Same class: a peer that started a handshake and went silent. One
                                // line per window, as above.
                                //
                                // And the same identity as the branch above, which is the point of
                                // reading `io.peer_addr()` before the handshake takes the stream:
                                // until now only the failure branch used it, so the timeout wrote a
                                // bare line that says *someone* started a handshake and stopped
                                // talking, on a port nobody can name, from an address nobody can
                                // look up. That is the least informative line this file writes and
                                // the only field it was missing was already in hand.
                                let line = match peer_addr {
                                    Some(addr) => format!(
                                        "Downstream handshake timeout on {endpoint} from {addr}"
                                    ),
                                    None => format!("Downstream handshake timeout on {endpoint}"),
                                };
                                debug!("{line}");
                                if let Some(note) = crate::utils::log_window::note(&format!(
                                    "tls:timeout:{endpoint}"
                                )) {
                                    warn!("{line}{note}");
                                }
                            }
                        }
                    });
                }
                Err(e) => {
                    error!("Accept() failed {e}");
                    if let Some(io_error) = e
                        .root_cause()
                        .downcast_ref::<std::io::Error>()
                        .and_then(|e| e.raw_os_error())
                    {
                        // 24: too many open files. In this case accept() will continue return this
                        // error without blocking, which could use up all the resources
                        if io_error == 24 {
                            // call sleep to calm the thread down and wait for others to release
                            // some resources
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        }
                    }
                }
            }
        }

        stack.cleanup();
    }
}

#[async_trait]
impl<A: ServerApp + Send + Sync + 'static> ServiceTrait for Service<A> {
    async fn start_service(
        &mut self,
        #[cfg(unix)] fds: Option<ListenFds>,
        shutdown: ShutdownWatch,
        listeners_per_fd: usize,
    ) {
        let runtime = current_handle();
        let endpoints = match self
            .listeners
            .build(
                #[cfg(unix)]
                fds,
            )
            .await
        {
            Ok(endpoints) => endpoints,
            // `start_service` returns `()`, so there is nothing to hand the error back to, and
            // panicking here is not a way out: the panic lands in this service's thread while the
            // other services -- and the pid file -- stay in place, so the supervisor sees a live
            // process that serves nothing on the address it could not bind, and `Restart=` has
            // nothing to restart. The bind loop above already retried 30 times, one second apart
            // (`listeners/l4.rs`), so by here the port is not coming free: name it and leave
            // non-zero, the way a failed `load_fds` does in `bootstrap_services`.
            Err(e) => {
                error!("Failed to build listeners, exiting: {e}");
                std::process::exit(1);
            }
        };

        let app_logic = self
            .app_logic
            .take()
            .expect("can only start_service() once");
        let app_logic = Arc::new(app_logic);

        let mut handlers = Vec::new();

        endpoints.into_iter().for_each(|endpoint| {
            for _ in 0..listeners_per_fd {
                let shutdown = shutdown.clone();
                let my_app_logic = app_logic.clone();
                let endpoint = endpoint.clone();

                let jh = runtime.spawn(async move {
                    Self::run_endpoint(my_app_logic, endpoint, shutdown).await;
                });

                handlers.push(jh);
            }
        });

        futures::future::join_all(handlers).await;
        self.listeners.cleanup();
        app_logic.cleanup().await;
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn threads(&self) -> Option<usize> {
        self.threads
    }

    fn runtime_opts_override(&self, global: &RuntimeOpts) -> Option<RuntimeOpts> {
        self.runtime_opts_override
            .as_ref()
            .and_then(|override_fn| override_fn(global))
    }

    fn listen_addresses(&self) -> Option<Vec<String>> {
        Some(self.listeners.addresses())
    }
}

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

/// How long one source's first handshake failure stands in for the rest of its minute.
const HANDSHAKE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// One source's window: when it opened and how many of its failures went unwritten.
struct HandshakeWindow {
    opened: std::time::Instant,
    unwritten: u32,
}

/// Rate limit for handshake failures, per source address (`None` keys the aggregate for failures
/// that have no address to name, like an h2 preface that never arrived).
///
/// Handshake failures are weather, not faults: a distributed scan put 4 726 of them in six minutes
/// on a production host (peak 453 a minute, 34 from one address), and every line written pushes a
/// real one out of the admin log's 500-entry ring -- so the flood does not just cost disk, it
/// deletes the evidence that made the page worth opening. Each source gets its first failure per
/// minute verbatim; the rest are counted and ride along on the next line that is allowed through.
/// A count is lost only when a source goes completely silent mid-window.
///
/// `None` means: do not write this one. `Some(suffix)` means: write it, with this text appended to
/// say what it stands in for (empty when it is the first of its window).
pub(crate) fn handshake_log_note(addr: Option<std::net::IpAddr>) -> Option<String> {
    handshake_log_note_at(addr, std::time::Instant::now())
}

/// The window logic, with the clock handed in so it can be tested without waiting a minute.
fn handshake_log_note_at(addr: Option<std::net::IpAddr>, now: std::time::Instant) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static WINDOWS: OnceLock<Mutex<HashMap<std::net::IpAddr, HandshakeWindow>>> = OnceLock::new();
    let windows = WINDOWS.get_or_init(Default::default);
    let mut windows = windows.lock().unwrap_or_else(|e| e.into_inner());
    let key = addr.unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    if windows.len() > 4096 {
        // A spoofed-source flood must not turn this map into the thing that runs out of memory.
        windows.retain(|_, window| now.saturating_duration_since(window.opened) < HANDSHAKE_WINDOW);
    }
    match windows.entry(key) {
        // A source nobody has seen in a minute (or ever): write it, with nothing to report.
        std::collections::hash_map::Entry::Vacant(slot) => {
            slot.insert(HandshakeWindow {
                opened: now,
                unwritten: 0,
            });
            Some(String::new())
        }
        std::collections::hash_map::Entry::Occupied(mut slot) => {
            let window = slot.get_mut();
            if now.saturating_duration_since(window.opened) < HANDSHAKE_WINDOW {
                window.unwritten = window.unwritten.saturating_add(1);
                return None;
            }
            // The window expired: this one is written, and says how many it stands in for.
            let unwritten = std::mem::replace(&mut window.unwritten, 0);
            window.opened = now;
            Some(if unwritten == 0 {
                String::new()
            } else {
                format!(
                    " (+{unwritten} more in the last {}s, not written)",
                    HANDSHAKE_WINDOW.as_secs()
                )
            })
        }
    }
}

#[cfg(test)]
mod handshake_log_tests {
    use super::{handshake_log_note_at, HANDSHAKE_WINDOW};

    #[test]
    fn one_source_writes_its_first_failure_per_window_and_counts_the_rest() {
        let a: std::net::IpAddr = "203.0.113.77".parse().unwrap();
        let b: std::net::IpAddr = "203.0.113.78".parse().unwrap();
        let t0 = std::time::Instant::now();
        let step = std::time::Duration::from_secs(1);
        // The first failure of a window is written with nothing to report.
        assert_eq!(handshake_log_note_at(Some(a), t0), Some(String::new()));
        // The rest of that minute is swallowed.
        assert_eq!(handshake_log_note_at(Some(a), t0 + step), None);
        // Another source has its own window and is not silenced by the first one's flood.
        assert_eq!(handshake_log_note_at(Some(b), t0 + step), Some(String::new()));
        // The next window says how many it is standing in for.
        assert_eq!(
            handshake_log_note_at(Some(a), t0 + HANDSHAKE_WINDOW + step),
            Some(" (+1 more in the last 60s, not written)".to_string())
        );
        // And a window that swallowed nothing says so plainly.
        assert_eq!(
            handshake_log_note_at(Some(b), t0 + HANDSHAKE_WINDOW + step),
            Some(String::new())
        );
    }
}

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
        // the accept loop, until the system is shutting down
        loop {
            let new_io = tokio::select! { // TODO: consider biased for perf reason?
                new_io = stack.accept() => new_io,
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
            };
            match new_io {
                Ok(io) => {
                    let app = app_logic.clone();
                    let shutdown = shutdown.clone();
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
                                        // Rate limited per source: see `handshake_log_note`.
                                        let source = peer_addr
                                            .as_ref()
                                            .and_then(|a| a.as_inet())
                                            .map(|a| a.ip());
                                        if let Some(note) = handshake_log_note(source) {
                                            if let Some(addr) = peer_addr {
                                                warn!("Downstream handshake error from {addr}: {e}{note}");
                                            } else {
                                                warn!("Downstream handshake error: {e}{note}");
                                            }
                                        }
                                    }
                                }
                            }
                            Err(_) => {
                                // Same class: a peer that started a handshake and went silent. No
                                // address is in scope here, so these share one aggregate window.
                                if let Some(note) = handshake_log_note(None) {
                                    warn!("Downstream handshake timeout{note}");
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
        let endpoints = self
            .listeners
            .build(
                #[cfg(unix)]
                fds,
            )
            .await
            .expect("Failed to build listeners");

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

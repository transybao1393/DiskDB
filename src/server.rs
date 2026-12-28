use crate::auth::Password;
use crate::commands::CommandExecutor;
use crate::config::{Config, ConnectionLimits};
use crate::connection::Connection;
use crate::error::Result;
use crate::listener::{Accepted, Listeners};
use crate::shutdown::{self, ShutdownSignal};
use crate::storage::Storage;
use crate::tls::create_tls_acceptor;
use log::{error, info, warn};
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_native_tls::TlsAcceptor;

pub struct Server {
    config: Config,
    storage: Arc<dyn Storage>,
    executor: Arc<CommandExecutor>,
    tls_acceptor: Option<TlsAcceptor>,
}

impl Server {
    /// Create a server with its own [`CommandExecutor`] for `storage`.
    ///
    /// Read-modify-write commands such as `INCR` are atomic only among
    /// callers of the same executor. Do not run two servers created this way
    /// on one storage handle, and do not combine one with a
    /// [`Database`](crate::Database) or an executor of your own on the same
    /// storage: concurrent updates to a key from the two sides can be lost.
    /// Use [`Server::with_executor`], [`Database::server`](crate::Database::server)
    /// or [`Database::optimized_server`](crate::Database::optimized_server)
    /// to share one executor instead.
    pub fn new(config: Config, storage: Arc<dyn Storage>) -> Result<Self> {
        Self::with_executor(config, Arc::new(CommandExecutor::new(storage)))
    }

    /// Create a server that executes commands through `executor`, on the
    /// storage that executor was created with.
    ///
    /// Every server and embedded handle given the same executor shares its
    /// key locks, so their read-modify-write commands stay atomic with
    /// respect to each other. `Config::database_path`, `sync_mode`,
    /// `block_cache_mb` and `backup_path` are not used here: they were
    /// decided when the storage was opened.
    pub fn with_executor(config: Config, executor: Arc<CommandExecutor>) -> Result<Self> {
        let tls_acceptor = if config.use_tls {
            let cert_path = config.cert_path.as_ref()
                .ok_or_else(|| crate::error::DiskDBError::Protocol("TLS enabled but cert_path not provided".to_string()))?;
            let key_path = config.key_path.as_ref()
                .ok_or_else(|| crate::error::DiskDBError::Protocol("TLS enabled but key_path not provided".to_string()))?;
            
            Some(TlsAcceptor::from(create_tls_acceptor(cert_path, key_path)?))
        } else {
            None
        };

        Ok(Self {
            config,
            storage: executor.storage().clone(),
            executor,
            tls_acceptor,
        })
    }

    /// Serve until an error stops the server.
    pub async fn start(&self) -> Result<()> {
        self.start_with_shutdown(std::future::pending()).await
    }

    /// Serve until `shutdown` completes, then shut down gracefully.
    ///
    /// The listeners are closed, idle connections are closed at once and busy
    /// ones after the command they are executing has been answered.
    /// Connections still open after `Config::shutdown_timeout_secs` are
    /// aborted. Finally the storage is flushed to disk.
    pub async fn start_with_shutdown(&self, shutdown: impl Future<Output = ()> + Send) -> Result<()> {
        self.bind().await?.serve_with_shutdown(shutdown).await
    }

    /// Bind the configured listeners without serving yet.
    ///
    /// The returned value reports the addresses in use, which is how a caller
    /// that set `Config::server_port` to 0 learns the port the operating
    /// system assigned. Clients that connect before `serve` is called wait in
    /// the listen queue.
    pub async fn bind(&self) -> Result<BoundServer> {
        let listeners = Listeners::bind(&self.config, false).await?;
        info!("Server listening on {}", listeners.describe());

        if self.config.use_tls {
            info!("TLS enabled");
        }

        Ok(BoundServer {
            config: self.config.clone(),
            storage: self.storage.clone(),
            executor: self.executor.clone(),
            tls_acceptor: self.tls_acceptor.clone(),
            listeners,
        })
    }
}

/// A [`Server`] whose listeners are bound and that is ready to serve.
///
/// Dropping it closes the listeners and removes the Unix socket file.
pub struct BoundServer {
    config: Config,
    storage: Arc<dyn Storage>,
    executor: Arc<CommandExecutor>,
    tls_acceptor: Option<TlsAcceptor>,
    listeners: Listeners,
}

impl BoundServer {
    /// The TCP address being listened on, with the real port when port 0 was
    /// configured. `None` when TCP is disabled.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.listeners.tcp_addr()
    }

    /// The Unix socket being listened on, if one is configured.
    pub fn unix_socket_path(&self) -> Option<&Path> {
        self.listeners.unix_path()
    }

    /// The address of the metrics endpoint (`Config::metrics_port`), with
    /// the real port when port 0 was configured. `None` when there is none.
    pub fn metrics_addr(&self) -> Option<SocketAddr> {
        self.listeners.metrics_addr()
    }

    /// Serve until an error stops the server.
    pub async fn serve(self) -> Result<()> {
        self.serve_with_shutdown(std::future::pending()).await
    }

    /// Serve until `shutdown` completes, then shut down gracefully as
    /// described for [`Server::start_with_shutdown`].
    pub async fn serve_with_shutdown(self, shutdown: impl Future<Output = ()> + Send) -> Result<()> {
        let Self { config, storage, executor, tls_acceptor, mut listeners } = self;
        // What `INFO` says about this server, the slow-log threshold, and
        // the metrics endpoint if one is configured.
        let observation = crate::metrics_http::Observation::start(&config, &executor, &mut listeners);
        let metrics = executor.metrics().clone();
        // One limit for all listeners.
        let connection_limit = Arc::new(Semaphore::new(config.max_connections));
        let limits = config.connection_limits();
        let password = config.password.clone().map(Arc::new);

        // Keeps the other connections served while a command blocks its
        // worker thread. Lives until this function returns.
        let _watch = crate::watch::RuntimeWatch::start(executor.executing());

        let (trigger, signal) = shutdown::channel();
        let mut connections = JoinSet::new();
        tokio::pin!(shutdown);

        loop {
            let accepted = tokio::select! {
                biased;
                _ = &mut shutdown => break,
                // Reap finished connection tasks so the set does not grow.
                Some(_) = connections.join_next(), if !connections.is_empty() => continue,
                accepted = listeners.accept() => accepted,
            };
            let accepted = match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    // A failed accept (e.g. out of file descriptors) must not stop the server.
                    error!("Failed to accept connection: {}", e);
                    continue;
                }
            };
            let addr = accepted.peer();
            // The time a connection has to authenticate counts from here.
            let accepted_at = tokio::time::Instant::now();
            metrics.connection_received();

            let permit = match connection_limit.clone().try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    metrics.connection_rejected();
                    warn!("Connection limit of {} reached, rejecting {}", config.max_connections, addr);
                    continue;
                }
            };

            let executor = executor.clone();
            let tls_acceptor = tls_acceptor.clone();
            let signal = signal.clone();
            let password = password.clone();
            
            let connected = metrics.connection_opened();
            connections.spawn(async move {
                let _permit = permit;
                let _connected = connected;
                if let Err(e) = Self::handle_client(accepted, accepted_at, addr.clone(), executor, tls_acceptor, limits, password, signal).await {
                    error!("Error handling client {}: {}", addr, e);
                }
            });
        }

        // Stop accepting: from here on new connection attempts are refused,
        // and the Unix socket file is gone.
        let addr = listeners.describe();
        drop(listeners);
        // The metrics endpoint holds the executor too.
        observation.stop().await;
        info!("Server on {} stopped accepting connections", addr);
        // Release this server's reference; the connection tasks, and anyone
        // sharing the executor, hold the others.
        drop(executor);
        shutdown::finish(&trigger, &mut connections, config.shutdown_timeout(), storage.as_ref()).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_client(
        accepted: Accepted,
        accepted_at: tokio::time::Instant,
        addr: String,
        executor: Arc<CommandExecutor>,
        tls_acceptor: Option<TlsAcceptor>,
        limits: ConnectionLimits,
        password: Option<Arc<Password>>,
        mut shutdown: ShutdownSignal,
    ) -> Result<()> {
        // Replies are small and a client waits for each: without this,
        // Nagle's algorithm holds a reply back until the client's delayed
        // ACK of the one before (about 40 ms) whenever requests are
        // pipelined. Set before the TLS handshake, so TLS has it as well.
        if let Accepted::Tcp(stream, _) = &accepted {
            if let Err(e) = stream.set_nodelay(true) {
                warn!("Could not set TCP_NODELAY for {}: {}", addr, e);
            }
            executor.metrics().tcp_connection_accepted(stream.nodelay().unwrap_or(false));
        }
        let auth_deadline = limits.auth_deadline(password.is_some(), accepted_at);

        let connection = match (accepted, tls_acceptor) {
            (Accepted::Tcp(stream, _), Some(acceptor)) => {
                // A handshake in progress when shutdown starts is abandoned: no
                // request has been read yet.
                // It is bounded in time, or a peer that never sends its
                // ClientHello would keep its connection slot for ever: the
                // idle timeout only starts with the first request. On a
                // server with a password the handshake is part of the
                // time the connection has to authenticate.
                let limit = handshake_limit(&limits, auth_deadline);
                let handshake = tokio::select! {
                    biased;
                    _ = shutdown.triggered() => return Ok(()),
                    handshake = tokio::time::timeout(limit, acceptor.accept(stream)) => handshake,
                };
                let handshake = match handshake {
                    Ok(handshake) => handshake,
                    Err(_) => {
                        info!("Closing {}: no TLS handshake within {:?}", addr, limit);
                        return Ok(());
                    }
                };
                match handshake {
                    Ok(tls_stream) => Connection::Tls(tls_stream),
                    Err(e) => {
                        error!("TLS handshake failed for {}: {}", addr, e);
                        return Err(e.into());
                    }
                }
            }
            (Accepted::Tcp(stream, _), None) => Connection::Plain(stream),
            // TLS does not apply to the Unix socket.
            #[cfg(unix)]
            (Accepted::Unix(stream), _) => Connection::Unix(stream),
        };

        connection.handle_until(executor, addr, limits, password, shutdown, auth_deadline).await
    }
}

/// How long the TLS handshake of a connection may take: the handshake
/// timeout, or what is left until the connection must have authenticated
/// when that is less.
pub(crate) fn handshake_limit(limits: &ConnectionLimits, auth_deadline: Option<tokio::time::Instant>) -> std::time::Duration {
    let limit = limits.tls_handshake_timeout();
    match auth_deadline {
        Some(deadline) => limit.min(deadline.saturating_duration_since(tokio::time::Instant::now())),
        None => limit,
    }
}

use crate::auth::Password;
use crate::commands::CommandExecutor;
use crate::config::{Config, ConnectionLimits};
use crate::error::Result;
use crate::listener::{Accepted, Listeners};
use crate::network::{
    buffer_pool::GLOBAL_BUFFER_POOL,
    optimized_connection::OptimizedConnection,
};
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

/// Optimized server with network I/O improvements
pub struct OptimizedServer {
    config: Config,
    storage: Arc<dyn Storage>,
    executor: Arc<CommandExecutor>,
    tls_acceptor: Option<TlsAcceptor>,
}

impl OptimizedServer {
    /// Create a server with its own [`CommandExecutor`] for `storage`.
    ///
    /// Read-modify-write commands such as `INCR` are atomic only among
    /// callers of the same executor. Do not run two servers created this way
    /// on one storage handle, and do not combine one with a
    /// [`Database`](crate::Database) or an executor of your own on the same
    /// storage: concurrent updates to a key from the two sides can be lost.
    /// Use [`OptimizedServer::with_executor`], [`Database::server`](crate::Database::server)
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
    /// ones after the requests they have already read have been answered.
    /// Connections still open after `Config::shutdown_timeout_secs` are
    /// aborted. Finally the storage is flushed to disk.
    ///
    /// The io_uring server (Linux with the `io_uring` feature, TLS off, TCP
    /// only, no password) does not support shutdown: there `shutdown` is
    /// ignored. It does not support `AUTH` either, so a server with a
    /// password never uses it.
    pub async fn start_with_shutdown(&self, shutdown: impl Future<Output = ()> + Send) -> Result<()> {
        // Use io_uring on Linux if available. It binds its own TCP listener
        // and knows nothing about the Unix socket.
        #[cfg(all(target_os = "linux", feature = "io_uring"))]
        {
            // The io_uring server does not authenticate connections, so it
            // is never used when a password is configured, and protected
            // mode is checked before handing over to it.
            self.config.validate_listeners()?;
            if !self.config.use_tls
                && self.config.tcp_enabled
                && self.config.unix_socket_path.is_none()
                && self.config.password.is_none()
            {
                let addr = self.config.listen_addr()?.to_string();
                info!("Starting io_uring optimized server on {}", addr);
                warn!("The io_uring server does not support graceful shutdown");
                let executor = self.executor.clone();
                return crate::network::io_uring_server::create_io_uring_server(&addr, executor).await;
            }
        }

        self.bind().await?.serve_with_shutdown(shutdown).await
    }

    /// Bind the configured listeners without serving yet.
    ///
    /// The returned value reports the addresses in use, which is how a caller
    /// that set `Config::server_port` to 0 learns the port the operating
    /// system assigned. Clients that connect before `serve` is called wait in
    /// the listen queue.
    ///
    /// A server bound this way never uses io_uring.
    pub async fn bind(&self) -> Result<BoundOptimizedServer> {
        let listeners = Listeners::bind(&self.config, true).await?;
        info!("Optimized server listening on {}", listeners.describe());

        if self.config.use_tls {
            info!("TLS enabled");
        }

        Ok(BoundOptimizedServer {
            config: self.config.clone(),
            storage: self.storage.clone(),
            executor: self.executor.clone(),
            tls_acceptor: self.tls_acceptor.clone(),
            listeners,
        })
    }

    /// Get server statistics
    pub fn stats(&self) -> ServerStats {
        let buffer_stats = GLOBAL_BUFFER_POOL.stats();
        
        ServerStats {
            buffer_pool_stats: buffer_stats,
            optimizations_enabled: OptimizationsEnabled {
                c_parser: cfg!(feature = "c_parser"),
                memory_pool: cfg!(feature = "memory_pool"),
                io_uring: cfg!(all(target_os = "linux", feature = "io_uring")),
                vectored_io: true,
                tcp_nodelay: true,
                buffer_pooling: true,
            },
        }
    }
}

/// An [`OptimizedServer`] whose listeners are bound and that is ready to
/// serve.
///
/// Dropping it closes the listeners and removes the Unix socket file.
pub struct BoundOptimizedServer {
    config: Config,
    storage: Arc<dyn Storage>,
    executor: Arc<CommandExecutor>,
    tls_acceptor: Option<TlsAcceptor>,
    listeners: Listeners,
}

impl BoundOptimizedServer {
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
    /// described for [`OptimizedServer::start_with_shutdown`].
    pub async fn serve_with_shutdown(self, shutdown: impl Future<Output = ()> + Send) -> Result<()> {
        let Self { config, storage, executor, tls_acceptor, mut listeners } = self;
        // What `INFO` says about this server, the slow-log threshold, and
        // the metrics endpoint if one is configured.
        let observation = crate::metrics_http::Observation::start(&config, &executor, &mut listeners);
        let metrics = executor.metrics().clone();

        // Pre-allocate buffers
        info!("Pre-allocating network buffers...");
        GLOBAL_BUFFER_POOL.preallocate(200, 100, 20);

        let buffer_pool = GLOBAL_BUFFER_POOL.clone();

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
                    error!("Failed to accept connection: {}", e);
                    continue;
                }
            };
            let addr = accepted.peer();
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
            let buffer_pool = buffer_pool.clone();
            let signal = signal.clone();
            let password = password.clone();
            
            let connected = metrics.connection_opened();
            connections.spawn(async move {
                let _permit = permit;
                let _connected = connected;
                if let Err(e) = Self::handle_client(
                    accepted,
                    addr.clone(),
                    executor, 
                    tls_acceptor,
                    buffer_pool,
                    limits,
                    password,
                    signal,
                ).await {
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
        info!("Optimized server on {} stopped accepting connections", addr);
        // Release this server's reference; the connection tasks, and anyone
        // sharing the executor, hold the others.
        drop(executor);
        shutdown::finish(&trigger, &mut connections, config.shutdown_timeout(), storage.as_ref()).await
    }

    async fn handle_client(
        accepted: Accepted,
        addr: String,
        executor: Arc<CommandExecutor>,
        tls_acceptor: Option<TlsAcceptor>,
        buffer_pool: Arc<crate::network::buffer_pool::BufferPool>,
        limits: ConnectionLimits,
        password: Option<Arc<Password>>,
        mut shutdown: ShutdownSignal,
    ) -> Result<()> {
        let connection = match accepted {
            Accepted::Tcp(stream, peer) => {
                // Create optimized connection
                let connection = OptimizedConnection::accept(stream, peer).await?;

                // Handle TLS if enabled
                match (connection, tls_acceptor) {
                    (OptimizedConnection::Plain(stream), Some(acceptor)) => {
                        // A handshake in progress when shutdown starts is
                        // abandoned: no request has been read yet.
                        // It is bounded in time, or a peer that never
                        // sends its ClientHello would keep its connection
                        // slot for ever.
                        let limit = limits.tls_handshake_timeout();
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
                            Ok(tls_stream) => OptimizedConnection::Tls(tls_stream),
                            Err(e) => {
                                error!("TLS handshake failed for {}: {}", addr, e);
                                return Err(e.into());
                            }
                        }
                    }
                    (connection, _) => connection,
                }
            }
            // TLS and the TCP socket options do not apply to the Unix socket.
            #[cfg(unix)]
            Accepted::Unix(stream) => OptimizedConnection::Unix(stream),
        };

        // Handle with optimizations
        connection.handle(executor, addr, Some(buffer_pool), limits, password, shutdown).await
    }
}

#[derive(Debug)]
pub struct ServerStats {
    pub buffer_pool_stats: crate::network::buffer_pool::BufferPoolStats,
    pub optimizations_enabled: OptimizationsEnabled,
}

#[derive(Debug)]
pub struct OptimizationsEnabled {
    pub c_parser: bool,
    pub memory_pool: bool,
    pub io_uring: bool,
    pub vectored_io: bool,
    pub tcp_nodelay: bool,
    pub buffer_pooling: bool,
}
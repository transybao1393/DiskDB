use crate::commands::CommandExecutor;
use crate::config::{Config, ConnectionLimits};
use crate::connection::Connection;
use crate::error::Result;
use crate::storage::Storage;
use crate::tls::create_tls_acceptor;
use log::{error, info, warn};
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_native_tls::TlsAcceptor;

pub struct Server {
    config: Config,
    storage: Arc<dyn Storage>,
    tls_acceptor: Option<TlsAcceptor>,
}

impl Server {
    pub fn new(config: Config, storage: Arc<dyn Storage>) -> Result<Self> {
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
            storage,
            tls_acceptor,
        })
    }

    pub async fn start(&self) -> Result<()> {
        let addr = self.config.listen_addr()?;
        let listener = TcpListener::bind(addr).await?;
        info!("Server listening on {}", addr);
        
        if self.config.use_tls {
            info!("TLS enabled");
        }

        let executor = Arc::new(CommandExecutor::new(self.storage.clone()));

        let connection_limit = Arc::new(Semaphore::new(self.config.max_connections));
        let limits = self.config.connection_limits();

        loop {
            let (stream, addr) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    // A failed accept (e.g. out of file descriptors) must not stop the server.
                    error!("Failed to accept connection: {}", e);
                    continue;
                }
            };

            let permit = match connection_limit.clone().try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    warn!("Connection limit of {} reached, rejecting {}", self.config.max_connections, addr);
                    continue;
                }
            };

            let executor = executor.clone();
            let tls_acceptor = self.tls_acceptor.clone();
            
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(e) = Self::handle_client(stream, addr.to_string(), executor, tls_acceptor, limits).await {
                    error!("Error handling client {}: {}", addr, e);
                }
            });
        }
    }

    async fn handle_client(
        stream: TcpStream,
        addr: String,
        executor: Arc<CommandExecutor>,
        tls_acceptor: Option<TlsAcceptor>,
        limits: ConnectionLimits,
    ) -> Result<()> {
        let connection = if let Some(acceptor) = tls_acceptor {
            match acceptor.accept(stream).await {
                Ok(tls_stream) => Connection::Tls(tls_stream),
                Err(e) => {
                    error!("TLS handshake failed for {}: {}", addr, e);
                    return Err(e.into());
                }
            }
        } else {
            Connection::Plain(stream)
        };

        connection.handle(executor, addr, limits).await
    }
}
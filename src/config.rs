use crate::error::{DiskDBError, Result};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

/// Default cap on the length of one request line.
pub const DEFAULT_MAX_LINE_BYTES: usize = 1024 * 1024;

/// Per-connection limits applied while reading requests.
#[derive(Debug, Clone, Copy)]
pub struct ConnectionLimits {
    /// Longest accepted request line, in bytes, not counting the newline.
    pub max_line_bytes: usize,
    /// Close a connection that sends nothing for this long. `None` waits forever.
    pub idle_timeout: Option<Duration>,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self { max_line_bytes: DEFAULT_MAX_LINE_BYTES, idle_timeout: None }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// IP address to listen on. Defaults to the loopback interface.
    pub bind_address: String,
    pub server_port: u16,
    pub database_path: PathBuf,
    /// Directory that `BACKUP` writes to. Defaults to `<database_path>-backups`.
    pub backup_path: Option<PathBuf>,
    /// Longest accepted request line, in bytes.
    pub max_line_bytes: usize,
    /// Seconds a connection may stay silent before it is closed. 0 uses the
    /// server's default (no timeout for `Server`, 30 seconds for `OptimizedServer`).
    pub idle_timeout_secs: u64,
    /// RocksDB block cache size in megabytes.
    pub block_cache_mb: usize,
    pub use_tls: bool,
    pub cert_path: Option<PathBuf>,
    pub key_path: Option<PathBuf>,
    pub max_connections: usize,
    pub thread_pool_size: usize,
}

impl Config {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_env() -> Self {
        let mut config = Self::default();

        if let Ok(bind) = std::env::var("DISKDB_BIND") {
            if !bind.trim().is_empty() {
                config.bind_address = bind.trim().to_string();
            }
        }

        if let Ok(path) = std::env::var("DISKDB_BACKUP_PATH") {
            config.backup_path = Some(PathBuf::from(path));
        }

        if let Ok(max_line) = std::env::var("DISKDB_MAX_LINE_BYTES") {
            if let Ok(m) = max_line.parse::<usize>() {
                if m > 0 {
                    config.max_line_bytes = m;
                }
            }
        }

        if let Ok(idle) = std::env::var("DISKDB_IDLE_TIMEOUT") {
            if let Ok(secs) = idle.parse() {
                config.idle_timeout_secs = secs;
            }
        }

        if let Ok(cache) = std::env::var("DISKDB_CACHE_MB") {
            if let Ok(mb) = cache.parse() {
                config.block_cache_mb = mb;
            }
        }

        if let Ok(port) = std::env::var("DISKDB_PORT") {
            if let Ok(p) = port.parse() {
                config.server_port = p;
            }
        }
        
        if let Ok(path) = std::env::var("DISKDB_PATH") {
            config.database_path = PathBuf::from(path);
        }
        
        if let Ok(tls) = std::env::var("DISKDB_USE_TLS") {
            config.use_tls = tls.to_lowercase() == "true" || tls == "1";
        }
        
        if let Ok(cert) = std::env::var("DISKDB_CERT_PATH") {
            config.cert_path = Some(PathBuf::from(cert));
        }
        
        if let Ok(key) = std::env::var("DISKDB_KEY_PATH") {
            config.key_path = Some(PathBuf::from(key));
        }
        
        if let Ok(max_conn) = std::env::var("DISKDB_MAX_CONNECTIONS") {
            if let Ok(m) = max_conn.parse() {
                config.max_connections = m;
            }
        }
        
        config
    }

    /// The socket address to listen on.
    pub fn listen_addr(&self) -> Result<SocketAddr> {
        let ip: IpAddr = self.bind_address.parse().map_err(|_| {
            DiskDBError::Config(format!(
                "Invalid bind address '{}': expected an IP address such as 127.0.0.1 or 0.0.0.0",
                self.bind_address
            ))
        })?;
        Ok(SocketAddr::new(ip, self.server_port))
    }

    /// Limits applied to each client connection.
    pub fn connection_limits(&self) -> ConnectionLimits {
        ConnectionLimits {
            max_line_bytes: self.max_line_bytes,
            idle_timeout: match self.idle_timeout_secs {
                0 => None,
                secs => Some(Duration::from_secs(secs)),
            },
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_address: "127.0.0.1".to_string(),
            server_port: 6380,
            database_path: PathBuf::from("diskdb"),
            backup_path: None,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            idle_timeout_secs: 0,
            block_cache_mb: 64,
            use_tls: false,
            cert_path: None,
            key_path: None,
            max_connections: 1000,
            thread_pool_size: num_cpus::get(),
        }
    }
}
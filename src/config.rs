use crate::auth::Password;
use crate::error::{DiskDBError, Result};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

/// Default cap on the length of one request line.
pub const DEFAULT_MAX_LINE_BYTES: usize = 1024 * 1024;

/// Default cap on the size of one RESP request.
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;

/// Most arguments one RESP request may have, counting the command name.
pub const MAX_REQUEST_ARGS: usize = 1024 * 1024;

/// Default for [`Config::max_transaction_commands`].
///
/// An `EXEC` holds the executor's exclusive lock while its commands run, so
/// every other client waits for all of them: the bound on the queue is also
/// a bound on that wait. 65,536 leaves room for the bulk loads that client
/// libraries send as one transaction (a redis-py pipeline is transactional
/// unless told otherwise, and loaders batch thousands of commands into
/// one), and is a sixteenth of what a single request may have in arguments.
pub const DEFAULT_MAX_TRANSACTION_COMMANDS: usize = 64 * 1024;

/// Default for [`Config::auth_timeout_secs`].
pub const DEFAULT_AUTH_TIMEOUT_SECS: u64 = 10;

/// What each command queued between `MULTI` and `EXEC` counts for, on top
/// of the bytes of its arguments, against the size a connection's queue
/// may have (`max_request_bytes`).
pub const QUEUED_COMMAND_OVERHEAD_BYTES: usize = 64;

/// Cap on the size of one RESP request on a connection that has not
/// authenticated yet, when the server has a password.
pub const UNAUTHENTICATED_MAX_REQUEST_BYTES: usize = 16 * 1024;

/// Most arguments of one RESP request on a connection that has not
/// authenticated yet, when the server has a password.
pub const UNAUTHENTICATED_MAX_REQUEST_ARGS: usize = 10;

/// Longest a TLS handshake may take, from the accepted TCP connection to
/// the established session. See [`ConnectionLimits::tls_handshake_timeout`].
pub const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-connection limits applied while reading requests.
#[derive(Debug, Clone, Copy)]
pub struct ConnectionLimits {
    /// Longest accepted request line, in bytes, not counting the newline.
    /// Applies to line-protocol requests.
    pub max_line_bytes: usize,
    /// Largest accepted RESP request, in bytes, counting its length headers
    /// and line terminators.
    pub max_request_bytes: usize,
    /// Most arguments in one RESP request, counting the command name.
    pub max_request_args: usize,
    /// Most commands one connection may queue between `MULTI` and `EXEC`.
    /// The queued commands may also hold at most `max_request_bytes` bytes
    /// together, counting [`QUEUED_COMMAND_OVERHEAD_BYTES`] for each.
    pub max_transaction_commands: usize,
    /// Close a connection that sends nothing for this long. `None` waits forever.
    pub idle_timeout: Option<Duration>,
    /// On a server with a password: close a connection that has not
    /// authenticated this long after it was accepted. `None` sets no
    /// deadline. Without a password it has no effect.
    pub auth_timeout: Option<Duration>,
}

impl ConnectionLimits {
    /// How long a TLS handshake may take before the connection is closed:
    /// [`TLS_HANDSHAKE_TIMEOUT`], or the idle timeout when that is shorter.
    ///
    /// The idle timeout only starts with the first request, so without this
    /// bound a peer that connects and never sends its ClientHello (or stops
    /// in the middle of the handshake) would hold a connection slot for
    /// ever. It applies with no idle timeout configured as well: a
    /// handshake has no reason to pause.
    pub fn tls_handshake_timeout(&self) -> Duration {
        match self.idle_timeout {
            Some(idle) => idle.min(TLS_HANDSHAKE_TIMEOUT),
            None => TLS_HANDSHAKE_TIMEOUT,
        }
    }

    /// When a connection accepted at `accepted` must have authenticated by,
    /// on a server that has a password (`password_set`): `accepted` plus
    /// [`ConnectionLimits::auth_timeout`]. `None` when the server has no
    /// password or no deadline is configured.
    ///
    /// The deadline is a point in time fixed when the connection is
    /// accepted. Nothing the peer sends moves it: not a refused command,
    /// not a failed `AUTH`, not a TLS handshake drawn out byte by byte.
    pub fn auth_deadline(&self, password_set: bool, accepted: tokio::time::Instant) -> Option<tokio::time::Instant> {
        if !password_set {
            return None;
        }
        // A time too far off to be represented is no deadline.
        self.auth_timeout.and_then(|limit| accepted.checked_add(limit))
    }
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            max_request_args: MAX_REQUEST_ARGS,
            max_transaction_commands: DEFAULT_MAX_TRANSACTION_COMMANDS,
            idle_timeout: None,
            auth_timeout: Some(Duration::from_secs(DEFAULT_AUTH_TIMEOUT_SECS)),
        }
    }
}

/// When writes are forced to stable storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    /// Sync the write-ahead log before acknowledging each write.
    Always,
    /// Sync the write-ahead log from a background thread about once a second.
    #[default]
    EverySec,
    /// Never sync explicitly; the operating system decides when data reaches disk.
    No,
}

impl SyncMode {
    /// The name accepted by `DISKDB_SYNC`.
    pub fn as_str(&self) -> &'static str {
        match self {
            SyncMode::Always => "always",
            SyncMode::EverySec => "everysec",
            SyncMode::No => "no",
        }
    }
}

impl std::fmt::Display for SyncMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SyncMode {
    type Err = DiskDBError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "always" => Ok(SyncMode::Always),
            "everysec" => Ok(SyncMode::EverySec),
            "no" => Ok(SyncMode::No),
            _ => Err(DiskDBError::Config(format!(
                "Invalid sync mode '{}': expected one of always, everysec, no",
                s
            ))),
        }
    }
}

/// What opening a database does when its write-ahead log is damaged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WalRecoveryMode {
    /// Replay the log up to the first record that is damaged or incomplete
    /// and drop the rest (RocksDB's point-in-time recovery). A record cut
    /// off by a crash or a power cut is recovered from without anyone
    /// having to act; so is damage in the middle of the log, at the price
    /// of every write recorded after it.
    #[default]
    PointInTime,
    /// Refuse to open if any record of the log is damaged or incomplete
    /// (RocksDB's absolute-consistency recovery). Nothing is dropped
    /// silently; but a last record cut off by a crash or a power cut,
    /// which can happen with any sync mode other than `always`, also
    /// keeps the database from opening until it is opened once in
    /// point-in-time mode.
    Strict,
}

impl WalRecoveryMode {
    /// The name accepted by `DISKDB_WAL_RECOVERY`.
    pub fn as_str(&self) -> &'static str {
        match self {
            WalRecoveryMode::PointInTime => "point-in-time",
            WalRecoveryMode::Strict => "strict",
        }
    }
}

impl std::fmt::Display for WalRecoveryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for WalRecoveryMode {
    type Err = DiskDBError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "point-in-time" => Ok(WalRecoveryMode::PointInTime),
            "strict" => Ok(WalRecoveryMode::Strict),
            _ => Err(DiskDBError::Config(format!(
                "Invalid write-ahead log recovery mode '{}': expected one of point-in-time, strict",
                s
            ))),
        }
    }
}

/// Parse an octal file mode of permission bits only, such as `600` or `0660`.
fn parse_socket_mode(text: &str) -> Option<u32> {
    let text = text.trim();
    if text.is_empty() || text.len() > 4 || !text.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return None;
    }
    u32::from_str_radix(text, 8).ok().filter(|mode| *mode <= 0o777)
}

#[derive(Debug, Clone)]
pub struct Config {
    /// IP address to listen on. Defaults to the loopback interface.
    pub bind_address: String,
    /// TCP port to listen on. 0 lets the operating system pick a free port;
    /// `Server::bind` reports which one.
    pub server_port: u16,
    /// Listen on TCP. May only be turned off when `unix_socket_path` is set.
    pub tcp_enabled: bool,
    /// Also listen on a Unix domain socket at this path (Unix only). TLS is
    /// never used on this socket, even when `use_tls` is on.
    pub unix_socket_path: Option<PathBuf>,
    /// File mode of the Unix socket. Defaults to `0o600`: owner only.
    pub unix_socket_mode: u32,
    pub database_path: PathBuf,
    /// Directory that `BACKUP` writes to. Defaults to `<database_path>-backups`.
    pub backup_path: Option<PathBuf>,
    /// Longest accepted request line, in bytes. Applies to line-protocol
    /// requests.
    pub max_line_bytes: usize,
    /// Largest accepted RESP request, in bytes, counting its length headers
    /// and line terminators. Before a connection has authenticated the
    /// limit is [`UNAUTHENTICATED_MAX_REQUEST_BYTES`] if that is smaller.
    pub max_request_bytes: usize,
    /// Most commands one connection may queue between `MULTI` and `EXEC`.
    /// A command past the limit is refused and the transaction's `EXEC`
    /// answers `EXECABORT`.
    pub max_transaction_commands: usize,
    /// Seconds a connection may stay silent before it is closed. 0 uses the
    /// server's default (no timeout for `Server`, 30 seconds for `OptimizedServer`).
    pub idle_timeout_secs: u64,
    /// Seconds a connection has, from the moment it is accepted, to
    /// authenticate when the server has a password; one that has not by
    /// then is closed. The time of a TLS handshake counts. 0 sets no
    /// deadline. No effect on a server without a password. Defaults to
    /// [`DEFAULT_AUTH_TIMEOUT_SECS`].
    pub auth_timeout_secs: u64,
    /// RocksDB block cache size in megabytes.
    pub block_cache_mb: usize,
    /// When writes are synced to disk. Defaults to once a second.
    pub sync_mode: SyncMode,
    /// What to do at startup when the write-ahead log is damaged. Defaults
    /// to point-in-time recovery.
    pub wal_recovery: WalRecoveryMode,
    /// The storage format a new, empty database is created in: 2 (the
    /// default) or 1. A database that already exists keeps the format it
    /// was created in, whatever this says; `diskdb migrate` converts one.
    pub storage_format: u32,
    /// Whether a format-2 database is opened with its index and read
    /// settings (`StorageOptions::format2`). On by default; turning it off
    /// opens the database with the RocksDB options of a format-1 database.
    /// It changes nothing on disk that a later open cannot read, and has
    /// no effect on a format-1 database.
    pub format2_tuning: bool,
    /// Seconds a shutdown waits for open connections to finish before the
    /// remaining ones are aborted.
    pub shutdown_timeout_secs: u64,
    pub use_tls: bool,
    pub cert_path: Option<PathBuf>,
    pub key_path: Option<PathBuf>,
    /// Shared password that every network connection (TCP, TLS and Unix
    /// socket) must present with `AUTH` before any other command. `None`
    /// means no authentication. Its `Debug` output is redacted.
    pub password: Option<Password>,
    /// Refuse to listen on a non-loopback TCP address without a password.
    /// On by default.
    pub protected_mode: bool,
    pub max_connections: usize,
    pub thread_pool_size: usize,
    /// A command that takes at least this many milliseconds is logged as a
    /// warning and kept in the slow log (`SLOWLOG GET`). 0 turns the slow
    /// log off. Defaults to [`DEFAULT_SLOWLOG_MS`](crate::metrics::DEFAULT_SLOWLOG_MS).
    pub slowlog_ms: u64,
    /// Serve metrics in the Prometheus text format over plain HTTP on this
    /// port of `bind_address` (`GET /metrics`). `None`, the default, serves
    /// none. 0 lets the operating system pick a free port, which
    /// `BoundServer::metrics_addr` reports. The endpoint asks for no
    /// password and serves numbers and command names only.
    pub metrics_port: Option<u16>,
    /// Milliseconds between two runs of the background sweeper that removes
    /// expired keys. 0 turns the sweeper off: expired keys stay hidden, and
    /// stay on disk until a write to the same key replaces them. Defaults
    /// to [`DEFAULT_SWEEP_INTERVAL_MS`](crate::sweeper::DEFAULT_SWEEP_INTERVAL_MS).
    pub expire_sweep_interval_ms: u64,
    /// How many keys one run of the sweeper looks at. 0 turns the sweeper
    /// off. Defaults to [`DEFAULT_SWEEP_BUDGET`](crate::sweeper::DEFAULT_SWEEP_BUDGET).
    pub expire_sweep_budget: usize,
    /// The sweeper removes nothing while the system clock is more than this
    /// many milliseconds ahead of where the time that has really passed
    /// puts it. See [`crate::sweeper`]. At least 1.
    pub expire_clock_jump_ms: u64,
    /// Seconds the system clock must stay ahead before the sweeper accepts
    /// its time and removes expired keys again.
    pub expire_clock_hold_secs: u64,
    /// How many `SCAN` cursors the server remembers. When more walks are
    /// in progress, the cursor that went unused longest is forgotten and
    /// its walk has to start again. At least 1. Defaults to
    /// [`DEFAULT_CURSOR_CAPACITY`](crate::keyscan::DEFAULT_CURSOR_CAPACITY).
    pub scan_cursors: usize,
    /// The most keys `KEYS` returns; a pattern that matches more is
    /// refused with an error that points to `SCAN`. At least 1. Defaults
    /// to [`DEFAULT_KEYS_LIMIT`](crate::keyscan::DEFAULT_KEYS_LIMIT).
    pub keys_limit: usize,
}

impl Config {
    pub fn new() -> Self {
        Self::default()
    }

    /// Read the configuration from `DISKDB_*` environment variables.
    ///
    /// An empty value counts as unset for every variable. Fails if a
    /// numeric variable (`DISKDB_PORT`, `DISKDB_MAX_CONNECTIONS`,
    /// `DISKDB_MAX_LINE_BYTES`, `DISKDB_MAX_REQUEST_BYTES`,
    /// `DISKDB_IDLE_TIMEOUT`, `DISKDB_AUTH_TIMEOUT`, `DISKDB_SHUTDOWN_TIMEOUT`, `DISKDB_CACHE_MB`,
    /// `DISKDB_SLOWLOG_MS`, `DISKDB_METRICS_PORT`,
    /// `DISKDB_EXPIRE_SWEEP_INTERVAL_MS`, `DISKDB_EXPIRE_SWEEP_BUDGET`,
    /// `DISKDB_EXPIRE_CLOCK_JUMP_MS`, `DISKDB_EXPIRE_CLOCK_HOLD_SECS`,
    /// `DISKDB_SCAN_CURSORS`, `DISKDB_KEYS_LIMIT`)
    /// is not a number in its range, if `DISKDB_USE_TLS` is not a true/false
    /// value, if `DISKDB_SYNC` is set to a value that is not a sync mode, if
    /// `DISKDB_WAL_RECOVERY` is not `point-in-time` or `strict`, if
    /// `DISKDB_STORAGE_FORMAT` is not `1` or `2`, if `DISKDB_FORMAT2_TUNING`
    /// is not an on/off value, if
    /// `DISKDB_UNIX_SOCKET_PERM` is not an octal file mode, if `DISKDB_TCP`
    /// or `DISKDB_PROTECTED_MODE` is not an on/off value, if the password
    /// settings are unusable (both `DISKDB_PASSWORD` and
    /// `DISKDB_PASSWORD_FILE` set, an unreadable or empty password file, a
    /// password the protocol cannot carry), or if the listeners asked for
    /// cannot be provided (see [`Config::validate_listeners`]).
    pub fn from_env() -> Result<Self> {
        let mut config = Self::default();

        if let Ok(sync) = std::env::var("DISKDB_SYNC") {
            // An empty value is treated as unset, like `DISKDB_BIND`.
            if !sync.trim().is_empty() {
                config.sync_mode = sync.parse().map_err(|_| {
                    DiskDBError::Config(format!(
                        "Invalid DISKDB_SYNC value '{}': expected one of always, everysec, no",
                        sync
                    ))
                })?;
            }
        }

        if let Ok(mode) = std::env::var("DISKDB_WAL_RECOVERY") {
            // An empty value is treated as unset.
            if !mode.trim().is_empty() {
                config.wal_recovery = mode.parse().map_err(|_| {
                    DiskDBError::Config(format!(
                        "Invalid DISKDB_WAL_RECOVERY value '{}': expected one of point-in-time, strict",
                        mode
                    ))
                })?;
            }
        }

        if let Ok(format) = std::env::var("DISKDB_STORAGE_FORMAT") {
            // An empty value is treated as unset.
            match format.trim() {
                "" => {}
                "1" => config.storage_format = 1,
                "2" => config.storage_format = 2,
                _ => {
                    return Err(DiskDBError::Config(format!(
                        "Invalid DISKDB_STORAGE_FORMAT value '{}': expected 1 or 2",
                        format
                    )))
                }
            }
        }

        if let Ok(bind) = std::env::var("DISKDB_BIND") {
            if !bind.trim().is_empty() {
                config.bind_address = bind.trim().to_string();
            }
        }

        if let Ok(path) = std::env::var("DISKDB_UNIX_SOCKET") {
            if !path.is_empty() {
                config.unix_socket_path = Some(PathBuf::from(path));
            }
        }

        if let Ok(mode) = std::env::var("DISKDB_UNIX_SOCKET_PERM") {
            if !mode.trim().is_empty() {
                config.unix_socket_mode = parse_socket_mode(&mode).ok_or_else(|| {
                    DiskDBError::Config(format!(
                        "Invalid DISKDB_UNIX_SOCKET_PERM value '{}': expected an octal file mode such as 600 or 660",
                        mode
                    ))
                })?;
            }
        }

        if let Ok(tcp) = std::env::var("DISKDB_TCP") {
            match tcp.trim().to_ascii_lowercase().as_str() {
                "" => {}
                "off" | "false" | "0" => config.tcp_enabled = false,
                "on" | "true" | "1" => config.tcp_enabled = true,
                _ => {
                    return Err(DiskDBError::Config(format!(
                        "Invalid DISKDB_TCP value '{}': expected on or off",
                        tcp
                    )))
                }
            }
        }

        if let Ok(tuning) = std::env::var("DISKDB_FORMAT2_TUNING") {
            match tuning.trim().to_ascii_lowercase().as_str() {
                "" => {}
                "off" | "false" | "0" => config.format2_tuning = false,
                "on" | "true" | "1" => config.format2_tuning = true,
                _ => {
                    return Err(DiskDBError::Config(format!(
                        "Invalid DISKDB_FORMAT2_TUNING value '{}': expected on or off",
                        tuning
                    )))
                }
            }
        }

        if let Some(path) = env_path("DISKDB_BACKUP_PATH") {
            config.backup_path = Some(path);
        }

        // A number that does not parse must not fall back to the default:
        // a mistyped port would otherwise listen on 6380.
        if let Some(bytes) = env_number::<usize>("DISKDB_MAX_LINE_BYTES", "a number of bytes of at least 1")? {
            config.max_line_bytes = at_least_one("DISKDB_MAX_LINE_BYTES", bytes, "a number of bytes of at least 1")?;
        }

        if let Some(bytes) = env_number::<usize>("DISKDB_MAX_REQUEST_BYTES", "a number of bytes of at least 1")? {
            config.max_request_bytes = at_least_one("DISKDB_MAX_REQUEST_BYTES", bytes, "a number of bytes of at least 1")?;
        }

        if let Some(commands) =
            env_number::<usize>("DISKDB_MAX_TRANSACTION_COMMANDS", "a number of commands of at least 1")?
        {
            config.max_transaction_commands =
                at_least_one("DISKDB_MAX_TRANSACTION_COMMANDS", commands, "a number of commands of at least 1")?;
        }

        if let Some(secs) = env_number("DISKDB_IDLE_TIMEOUT", "a whole number of seconds, 0 for no timeout")? {
            config.idle_timeout_secs = secs;
        }

        if let Some(secs) = env_number("DISKDB_AUTH_TIMEOUT", "a whole number of seconds, 0 for no deadline")? {
            config.auth_timeout_secs = secs;
        }

        if let Some(secs) = env_number("DISKDB_SHUTDOWN_TIMEOUT", "a whole number of seconds")? {
            config.shutdown_timeout_secs = secs;
        }

        if let Some(mb) = env_number("DISKDB_CACHE_MB", "a whole number of megabytes")? {
            config.block_cache_mb = mb;
        }

        if let Some(port) = env_number("DISKDB_PORT", "a port number from 0 to 65535")? {
            config.server_port = port;
        }

        if let Some(path) = env_path("DISKDB_PATH") {
            config.database_path = path;
        }

        if let Ok(tls) = std::env::var("DISKDB_USE_TLS") {
            match tls.trim().to_ascii_lowercase().as_str() {
                "" => {}
                "off" | "false" | "0" | "no" => config.use_tls = false,
                "on" | "true" | "1" | "yes" => config.use_tls = true,
                _ => {
                    return Err(DiskDBError::Config(format!(
                        "Invalid DISKDB_USE_TLS value '{}': expected true or false",
                        tls
                    )))
                }
            }
        }

        if let Some(cert) = env_path("DISKDB_CERT_PATH") {
            config.cert_path = Some(cert);
        }

        if let Some(key) = env_path("DISKDB_KEY_PATH") {
            config.key_path = Some(key);
        }

        if let Some(connections) = env_number::<usize>("DISKDB_MAX_CONNECTIONS", "a number of connections of at least 1")? {
            config.max_connections =
                at_least_one("DISKDB_MAX_CONNECTIONS", connections, "a number of connections of at least 1")?;
        }

        if let Some(ms) = env_number("DISKDB_SLOWLOG_MS", "a whole number of milliseconds, 0 to turn the slow log off")? {
            config.slowlog_ms = ms;
        }

        if let Some(port) = env_number("DISKDB_METRICS_PORT", "a port number from 0 to 65535")? {
            config.metrics_port = Some(port);
        }

        if let Some(ms) = env_number(
            "DISKDB_EXPIRE_SWEEP_INTERVAL_MS",
            "a whole number of milliseconds, 0 to turn the removal of expired keys in the background off",
        )? {
            config.expire_sweep_interval_ms = ms;
        }

        if let Some(keys) = env_number(
            "DISKDB_EXPIRE_SWEEP_BUDGET",
            "a whole number of keys, 0 to turn the removal of expired keys in the background off",
        )? {
            config.expire_sweep_budget = keys;
        }

        let expected = "a number of milliseconds of at least 1";
        if let Some(ms) = env_number::<u64>("DISKDB_EXPIRE_CLOCK_JUMP_MS", expected)? {
            if ms == 0 {
                return Err(invalid_number("DISKDB_EXPIRE_CLOCK_JUMP_MS", "0", expected));
            }
            config.expire_clock_jump_ms = ms;
        }

        if let Some(secs) = env_number("DISKDB_EXPIRE_CLOCK_HOLD_SECS", "a whole number of seconds")? {
            config.expire_clock_hold_secs = secs;
        }

        if let Some(cursors) = env_number::<usize>("DISKDB_SCAN_CURSORS", "a number of cursors of at least 1")? {
            config.scan_cursors = at_least_one("DISKDB_SCAN_CURSORS", cursors, "a number of cursors of at least 1")?;
        }

        if let Some(keys) = env_number::<usize>("DISKDB_KEYS_LIMIT", "a number of keys of at least 1")? {
            config.keys_limit = at_least_one("DISKDB_KEYS_LIMIT", keys, "a number of keys of at least 1")?;
        }

        config.password = password_from_env()?;

        if let Ok(mode) = std::env::var("DISKDB_PROTECTED_MODE") {
            match mode.trim().to_ascii_lowercase().as_str() {
                "" => {}
                "off" | "false" | "0" | "no" => config.protected_mode = false,
                "on" | "true" | "1" | "yes" => config.protected_mode = true,
                _ => {
                    return Err(DiskDBError::Config(format!(
                        "Invalid DISKDB_PROTECTED_MODE value '{}': expected on or off",
                        mode
                    )))
                }
            }
        }

        config.validate_listeners()?;
        Ok(config)
    }

    /// Check that the configured listeners can be provided: at least one of
    /// TCP and the Unix socket must be on, and the Unix socket needs a Unix
    /// platform. Also checks that the password, if any, is one a client can
    /// send, and applies protected mode: a TCP listener on a non-loopback
    /// address needs a password unless `protected_mode` is off. The Unix
    /// socket is local and never needs one. The servers check all of this
    /// again when they bind.
    pub fn validate_listeners(&self) -> Result<()> {
        if cfg!(not(unix)) && self.unix_socket_path.is_some() {
            return Err(DiskDBError::Config(
                "Unix domain sockets (DISKDB_UNIX_SOCKET) are not supported on this platform".to_string(),
            ));
        }
        if !self.tcp_enabled && self.unix_socket_path.is_none() {
            return Err(DiskDBError::Config(
                "TCP is disabled (DISKDB_TCP=off) and no Unix socket is configured (DISKDB_UNIX_SOCKET): the server would have nothing to listen on".to_string(),
            ));
        }
        if self.unix_socket_mode > 0o777 {
            return Err(DiskDBError::Config(format!(
                "Invalid Unix socket mode {:o}: expected permission bits between 000 and 777",
                self.unix_socket_mode
            )));
        }
        if let Some(password) = &self.password {
            password.validate()?;
        }
        if self.tcp_enabled && self.server_port != 0 && self.metrics_port == Some(self.server_port) {
            return Err(DiskDBError::Config(format!(
                "The metrics port (DISKDB_METRICS_PORT) and the server port (DISKDB_PORT) are both {}: they must differ",
                self.server_port
            )));
        }
        if self.protected_mode && self.password.is_none() {
            if let Some(ip) = self.remote_tcp_address() {
                return Err(DiskDBError::Config(format!(
                    "Protected mode: refusing to listen on the non-loopback address {} without a password. \
                     Set a password (DISKDB_PASSWORD or DISKDB_PASSWORD_FILE), or bind to a loopback address \
                     (DISKDB_BIND=127.0.0.1). To accept unauthenticated connections from other hosts anyway, \
                     set DISKDB_PROTECTED_MODE=off",
                    ip
                )));
            }
        }
        Ok(())
    }

    /// The TCP address to listen on, if TCP is enabled and the address is
    /// not a loopback one (127.0.0.0/8 or ::1). An address that does not
    /// parse is left for [`Config::listen_addr`] to report.
    fn remote_tcp_address(&self) -> Option<IpAddr> {
        if !self.tcp_enabled {
            return None;
        }
        self.bind_address.parse::<IpAddr>().ok().filter(|ip| !ip.is_loopback())
    }

    /// Warnings about the configured listeners that the servers log when
    /// they bind. Never contains the password.
    pub fn listener_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(ip) = self.remote_tcp_address() {
            if self.password.is_none() {
                warnings.push(format!(
                    "Protected mode is off and no password is set: anyone who can reach {} has full access",
                    ip
                ));
            } else if !self.use_tls {
                warnings.push(format!(
                    "A password is set but TLS is off on the non-loopback address {}: \
                     the password and all data cross the network in clear text. Enable TLS for remote access",
                    ip
                ));
            }
        }
        warnings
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

    /// The socket address of the metrics endpoint, if one is configured:
    /// `metrics_port` on `bind_address`.
    pub fn metrics_addr(&self) -> Result<Option<SocketAddr>> {
        let Some(port) = self.metrics_port else {
            return Ok(None);
        };
        Ok(Some(SocketAddr::new(self.listen_addr()?.ip(), port)))
    }

    /// How long a shutdown waits for open connections before aborting them.
    pub fn shutdown_timeout(&self) -> Duration {
        Duration::from_secs(self.shutdown_timeout_secs)
    }

    /// Limits applied to each client connection.
    pub fn connection_limits(&self) -> ConnectionLimits {
        ConnectionLimits {
            max_line_bytes: self.max_line_bytes,
            max_request_bytes: self.max_request_bytes,
            max_request_args: MAX_REQUEST_ARGS,
            max_transaction_commands: self.max_transaction_commands,
            idle_timeout: match self.idle_timeout_secs {
                0 => None,
                secs => Some(Duration::from_secs(secs)),
            },
            auth_timeout: match self.auth_timeout_secs {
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
            tcp_enabled: true,
            unix_socket_path: None,
            unix_socket_mode: 0o600,
            database_path: PathBuf::from("diskdb"),
            backup_path: None,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            max_transaction_commands: DEFAULT_MAX_TRANSACTION_COMMANDS,
            idle_timeout_secs: 0,
            auth_timeout_secs: DEFAULT_AUTH_TIMEOUT_SECS,
            block_cache_mb: 64,
            sync_mode: SyncMode::default(),
            wal_recovery: WalRecoveryMode::default(),
            storage_format: crate::storage::format::DEFAULT_NEW_FORMAT_VERSION,
            format2_tuning: true,
            shutdown_timeout_secs: 5,
            use_tls: false,
            cert_path: None,
            key_path: None,
            password: None,
            protected_mode: true,
            max_connections: 1000,
            thread_pool_size: num_cpus::get(),
            slowlog_ms: crate::metrics::DEFAULT_SLOWLOG_MS,
            metrics_port: None,
            expire_sweep_interval_ms: crate::sweeper::DEFAULT_SWEEP_INTERVAL_MS,
            expire_sweep_budget: crate::sweeper::DEFAULT_SWEEP_BUDGET,
            expire_clock_jump_ms: crate::sweeper::DEFAULT_MAX_CLOCK_JUMP_MS,
            expire_clock_hold_secs: crate::sweeper::DEFAULT_CLOCK_HOLD_SECS,
            scan_cursors: crate::keyscan::DEFAULT_CURSOR_CAPACITY,
            keys_limit: crate::keyscan::DEFAULT_KEYS_LIMIT,
        }
    }
}

/// A path from the environment. An empty value counts as unset.
fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// A number from the environment. An unset variable and an empty value give
/// `None`; anything that is not a number of type `T` (not a number at all,
/// negative, or too large) is an error that names the variable and the
/// value. `expected` says what would have been accepted.
fn env_number<T: std::str::FromStr>(name: &str, expected: &str) -> Result<Option<T>> {
    let Some(value) = std::env::var_os(name) else {
        return Ok(None);
    };
    let text = value.to_string_lossy();
    if text.trim().is_empty() {
        return Ok(None);
    }
    match value.to_str().and_then(|text| text.trim().parse::<T>().ok()) {
        Some(number) => Ok(Some(number)),
        None => Err(invalid_number(name, &text, expected)),
    }
}

/// Refuse 0 for a setting that has no use for it.
fn at_least_one(name: &str, number: usize, expected: &str) -> Result<usize> {
    if number == 0 {
        return Err(invalid_number(name, "0", expected));
    }
    Ok(number)
}

fn invalid_number(name: &str, value: &str, expected: &str) -> DiskDBError {
    DiskDBError::Config(format!("Invalid {} value '{}': expected {}", name, value, expected))
}

/// Read the password from `DISKDB_PASSWORD` or from the file named by
/// `DISKDB_PASSWORD_FILE`. An empty variable counts as unset. No error
/// contains the password.
fn password_from_env() -> Result<Option<Password>> {
    let inline = std::env::var_os("DISKDB_PASSWORD").filter(|value| !value.is_empty());
    let file = std::env::var_os("DISKDB_PASSWORD_FILE").filter(|value| !value.is_empty());

    let password = match (inline, file) {
        (None, None) => return Ok(None),
        (Some(_), Some(_)) => {
            return Err(DiskDBError::Config(
                "Both DISKDB_PASSWORD and DISKDB_PASSWORD_FILE are set: use only one".to_string(),
            ))
        }
        (Some(value), None) => value.into_string().map_err(|_| {
            DiskDBError::Config("DISKDB_PASSWORD is not valid UTF-8".to_string())
        })?,
        (None, Some(path)) => {
            let path = PathBuf::from(path);
            let bytes = std::fs::read(&path).map_err(|e| {
                DiskDBError::Config(format!(
                    "Cannot read the password file {} (DISKDB_PASSWORD_FILE): {}",
                    path.display(),
                    e
                ))
            })?;
            let mut text = String::from_utf8(bytes).map_err(|_| {
                DiskDBError::Config(format!(
                    "The password file {} (DISKDB_PASSWORD_FILE) is not valid UTF-8",
                    path.display()
                ))
            })?;
            // Files written by an editor or `echo` end with one newline.
            if text.ends_with('\n') {
                text.pop();
                if text.ends_with('\r') {
                    text.pop();
                }
            }
            if text.is_empty() {
                return Err(DiskDBError::Config(format!(
                    "The password file {} (DISKDB_PASSWORD_FILE) is empty",
                    path.display()
                )));
            }
            text
        }
    };

    let password = Password::new(password);
    password.validate()?;
    Ok(Some(password))
}

//! The listening sockets shared by `Server` and `OptimizedServer`: a TCP
//! listener, a Unix domain socket listener, or both.
//!
//! Binding is separate from serving so a caller can bind port 0 and read the
//! address the operating system assigned before any client connects.

use crate::config::Config;
use crate::error::Result;
use crate::network::optimized_connection::create_optimized_listener;
use std::net::SocketAddr;
use std::path::Path;
use tokio::net::{TcpListener, TcpStream};

/// The listeners one server accepts connections on. At least one is present.
pub(crate) struct Listeners {
    tcp: Option<(TcpListener, SocketAddr)>,
    /// The listener of the metrics endpoint, until the server that serves
    /// it takes it, and the address it is bound to.
    metrics: Option<TcpListener>,
    metrics_addr: Option<SocketAddr>,
    #[cfg(unix)]
    unix: Option<unix::UnixSocketListener>,
}

/// The error for a TCP address that could not be bound, naming the address
/// and the settings that choose it. An address in use keeps its I/O error
/// kind, for callers that look at it.
fn cannot_listen(addr: SocketAddr, error: crate::error::DiskDBError) -> crate::error::DiskDBError {
    use crate::error::DiskDBError;
    use std::io::ErrorKind;

    let DiskDBError::Io(error) = error else {
        return error;
    };
    let message = match error.kind() {
        ErrorKind::AddrInUse => format!(
            "address {} is already in use: another program, perhaps another DiskDB server, is listening on port {}. \
             Stop it, or choose another port with DISKDB_PORT (or another address with DISKDB_BIND)",
            addr,
            addr.port()
        ),
        ErrorKind::PermissionDenied => format!(
            "not permitted to listen on {}: {}. Ports below 1024 usually need special rights; choose another port \
             with DISKDB_PORT",
            addr, error
        ),
        ErrorKind::AddrNotAvailable => format!(
            "cannot listen on {}: {}. The address is not one of this machine's; choose another with DISKDB_BIND",
            addr, error
        ),
        _ => format!("cannot listen on {} (DISKDB_BIND, DISKDB_PORT): {}", addr, error),
    };
    DiskDBError::Io(std::io::Error::new(error.kind(), message))
}

/// One accepted connection.
pub(crate) enum Accepted {
    Tcp(TcpStream, SocketAddr),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl Accepted {
    /// The peer, for log messages.
    pub(crate) fn peer(&self) -> String {
        match self {
            Accepted::Tcp(_, addr) => addr.to_string(),
            #[cfg(unix)]
            Accepted::Unix(_) => "unix socket client".to_string(),
        }
    }
}

impl Listeners {
    /// Bind every listener `config` asks for. With `tuned_tcp` the TCP
    /// listener gets the socket options of the optimized server.
    pub(crate) async fn bind(config: &Config, tuned_tcp: bool) -> Result<Self> {
        config.validate_listeners()?;
        for warning in config.listener_warnings() {
            log::warn!("{}", warning);
        }

        let tcp = if config.tcp_enabled {
            let addr = config.listen_addr()?;
            let listener = if tuned_tcp {
                create_optimized_listener(&addr.to_string()).await
            } else {
                TcpListener::bind(addr).await.map_err(crate::error::DiskDBError::from)
            };
            let listener = listener.map_err(|e| cannot_listen(addr, e))?;
            // With port 0 this is where the assigned port becomes known.
            let addr = listener.local_addr()?;
            Some((listener, addr))
        } else {
            None
        };

        #[cfg(unix)]
        let unix = match &config.unix_socket_path {
            Some(path) => Some(unix::UnixSocketListener::bind(path, config.unix_socket_mode).await?),
            None => None,
        };

        // Last, so that a metrics port that cannot be had costs nothing
        // but the listeners above, which are dropped with the error.
        let (metrics, metrics_addr) = match config.metrics_addr()? {
            Some(addr) => {
                let listener = TcpListener::bind(addr).await.map_err(|e| {
                    crate::error::DiskDBError::Config(format!(
                        "Cannot listen on {} for the metrics endpoint (DISKDB_METRICS_PORT): {}",
                        addr, e
                    ))
                })?;
                let addr = listener.local_addr()?;
                (Some(listener), Some(addr))
            }
            None => (None, None),
        };

        Ok(Self {
            tcp,
            metrics,
            metrics_addr,
            #[cfg(unix)]
            unix,
        })
    }

    /// The address the metrics endpoint is bound to, if one is configured.
    pub(crate) fn metrics_addr(&self) -> Option<SocketAddr> {
        self.metrics_addr
    }

    /// The listener of the metrics endpoint, for the one who serves it.
    pub(crate) fn take_metrics(&mut self) -> Option<TcpListener> {
        self.metrics.take()
    }

    /// The address the TCP listener is bound to, if TCP is enabled.
    pub(crate) fn tcp_addr(&self) -> Option<SocketAddr> {
        self.tcp.as_ref().map(|(_, addr)| *addr)
    }

    /// The path of the Unix socket, if one is configured.
    pub(crate) fn unix_path(&self) -> Option<&Path> {
        #[cfg(unix)]
        {
            self.unix.as_ref().map(|unix| unix.path())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// All bound addresses, for log messages.
    pub(crate) fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(addr) = self.tcp_addr() {
            parts.push(addr.to_string());
        }
        if let Some(path) = self.unix_path() {
            parts.push(format!("unix:{}", path.display()));
        }
        parts.join(" and ")
    }

    /// Wait for the next connection on any listener. Cancel safe.
    #[cfg(unix)]
    pub(crate) async fn accept(&self) -> std::io::Result<Accepted> {
        match (&self.tcp, &self.unix) {
            (Some((tcp, _)), Some(unix)) => tokio::select! {
                accepted = tcp.accept() => accepted.map(|(stream, addr)| Accepted::Tcp(stream, addr)),
                accepted = unix.accept() => accepted.map(Accepted::Unix),
            },
            (Some((tcp, _)), None) => tcp.accept().await.map(|(stream, addr)| Accepted::Tcp(stream, addr)),
            (None, Some(unix)) => unix.accept().await.map(Accepted::Unix),
            // `bind` never returns a value without a listener.
            (None, None) => std::future::pending().await,
        }
    }

    /// Wait for the next connection. Cancel safe.
    #[cfg(not(unix))]
    pub(crate) async fn accept(&self) -> std::io::Result<Accepted> {
        match &self.tcp {
            Some((tcp, _)) => tcp.accept().await.map(|(stream, addr)| Accepted::Tcp(stream, addr)),
            None => std::future::pending().await,
        }
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::error::DiskDBError;
    use std::fs;
    use std::io::ErrorKind;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;
    use tokio::net::{UnixListener, UnixStream};

    /// Size of `sockaddr_un.sun_path`, which has to hold the path and a
    /// terminating NUL.
    const SUN_PATH_BYTES: usize = if cfg!(any(target_os = "linux", target_os = "android")) { 108 } else { 104 };
    /// Longest socket path that can be bound or connected to.
    const MAX_PATH_BYTES: usize = SUN_PATH_BYTES - 1;

    /// A listening Unix socket and the file that names it. Dropping it closes
    /// the listener and removes the file.
    pub(crate) struct UnixSocketListener {
        listener: UnixListener,
        file: SocketFile,
    }

    impl UnixSocketListener {
        /// Listen on `path` with file mode `mode`.
        ///
        /// A socket file left behind by a server that is no longer running is
        /// replaced. A socket something still accepts connections on, and any
        /// file that is not a socket, are left alone and reported as errors.
        ///
        /// The socket is bound inside a new directory only the owner can
        /// enter, given its mode there, and then moved to `path`, so it is
        /// never reachable with permissions looser than `mode`.
        pub(crate) async fn bind(path: &Path, mode: u32) -> Result<Self> {
            check_length(path, path)?;
            remove_if_stale(path).await?;

            let parent = match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            };
            let private_dir = create_private_dir(parent).map_err(|e| {
                DiskDBError::Config(format!("Cannot create Unix socket {}: {}", path.display(), e))
            })?;
            let result = bind_in(&private_dir, path, mode);
            let _ = fs::remove_dir(&private_dir);
            let (listener, file) = result?;
            Ok(Self { listener, file })
        }

        pub(crate) fn path(&self) -> &Path {
            &self.file.path
        }

        pub(crate) async fn accept(&self) -> std::io::Result<UnixStream> {
            self.listener.accept().await.map(|(stream, _)| stream)
        }
    }

    /// The socket file this process created. Dropping it removes the file,
    /// unless the path now names a different file.
    struct SocketFile {
        path: PathBuf,
        dev: u64,
        ino: u64,
    }

    impl Drop for SocketFile {
        fn drop(&mut self) {
            if let Ok(metadata) = fs::symlink_metadata(&self.path) {
                if metadata.dev() == self.dev && metadata.ino() == self.ino {
                    let _ = fs::remove_file(&self.path);
                }
            }
        }
    }

    /// Fail if `candidate` does not fit in a socket address. `configured` is
    /// the path the user asked for, named in the error.
    fn check_length(candidate: &Path, configured: &Path) -> Result<()> {
        let len = candidate.as_os_str().as_bytes().len();
        if len <= MAX_PATH_BYTES {
            return Ok(());
        }
        let detail = if candidate == configured {
            format!("it is {} bytes", len)
        } else {
            // The temporary name used while binding is the longer one.
            format!(
                "binding it needs a temporary path of {} bytes in the same directory",
                len
            )
        };
        Err(DiskDBError::Config(format!(
            "Unix socket path {} is too long: {}, and this platform allows at most {} bytes. Use a shorter path.",
            configured.display(),
            detail,
            MAX_PATH_BYTES
        )))
    }

    /// Make `path` free for a new socket, or explain why it is not.
    async fn remove_if_stale(path: &Path) -> Result<()> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(DiskDBError::Config(format!(
                    "Cannot inspect Unix socket path {}: {}",
                    path.display(),
                    e
                )))
            }
        };
        if !metadata.file_type().is_socket() {
            return Err(DiskDBError::Config(format!(
                "Unix socket path {} exists and is not a socket; refusing to replace it",
                path.display()
            )));
        }

        // A socket file nobody listens on refuses connections at once.
        let in_use = || {
            DiskDBError::Io(std::io::Error::new(
                ErrorKind::AddrInUse,
                format!(
                    "Unix socket {} is already in use: another process, perhaps another DiskDB server, is accepting \
                     connections on it. Stop it, or choose another path with DISKDB_UNIX_SOCKET",
                    path.display()
                ),
            ))
        };
        match tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(path)).await {
            Ok(Ok(_)) | Err(_) => Err(in_use()),
            Ok(Err(e)) if e.kind() == ErrorKind::ConnectionRefused => match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => Err(DiskDBError::Config(format!(
                    "Cannot remove stale Unix socket {}: {}",
                    path.display(),
                    e
                ))),
            },
            Ok(Err(e)) if e.kind() == ErrorKind::NotFound => Ok(()),
            Ok(Err(e)) => Err(DiskDBError::Config(format!(
                "Unix socket path {} exists and cannot be checked ({}); refusing to replace it",
                path.display(),
                e
            ))),
        }
    }

    /// Create a directory in `parent` that only the owner can enter.
    fn create_private_dir(parent: &Path) -> std::io::Result<PathBuf> {
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let mut last_error = None;
        for _ in 0..16 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.subsec_nanos())
                .unwrap_or(0);
            let unique = nanos.wrapping_add(COUNTER.fetch_add(1, Ordering::Relaxed)) & 0xff_ffff;
            // Kept short: the socket is bound under this name first, and
            // socket paths are limited to about 100 bytes.
            let dir = parent.join(format!(".dk{:x}-{:x}", std::process::id(), unique));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(dir),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => last_error = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last_error.unwrap_or_else(|| ErrorKind::AlreadyExists.into()))
    }

    /// Bind inside `private_dir`, set the mode and move the socket to `path`.
    fn bind_in(private_dir: &Path, path: &Path, mode: u32) -> Result<(UnixListener, SocketFile)> {
        let temporary = private_dir.join("s");
        check_length(&temporary, path)?;

        // Name the configured path in I/O errors; the bare error would not.
        let failed = |e: std::io::Error| {
            DiskDBError::Io(std::io::Error::new(
                e.kind(),
                format!("cannot create Unix socket {}: {}", path.display(), e),
            ))
        };

        let listener = UnixListener::bind(&temporary).map_err(failed)?;
        let result = (|| -> Result<SocketFile> {
            fs::set_permissions(&temporary, fs::Permissions::from_mode(mode)).map_err(failed)?;
            let metadata = fs::symlink_metadata(&temporary).map_err(failed)?;

            // A hard link never replaces an existing file, so a file that
            // appeared at `path` since the check above is not destroyed.
            match fs::hard_link(&temporary, path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    return Err(DiskDBError::Io(std::io::Error::new(
                        ErrorKind::AddrInUse,
                        format!(
                            "Unix socket {} is already in use: it was created while this server was starting. Choose \
                             another path with DISKDB_UNIX_SOCKET",
                            path.display()
                        ),
                    )));
                }
                // Not every filesystem can link a socket: move it instead.
                Err(_) => fs::rename(&temporary, path).map_err(failed)?,
            }
            Ok(SocketFile { path: path.to_path_buf(), dev: metadata.dev(), ino: metadata.ino() })
        })();
        let _ = fs::remove_file(&temporary);
        Ok((listener, result?))
    }
}

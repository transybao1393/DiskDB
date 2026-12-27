//! Tests for the Unix domain socket listener: configuration, the socket
//! file's lifecycle and permissions, and that Unix connections behave like
//! TCP connections.
//!
//! Nothing here depends on how fast the machine is: `DEADLINE` is reached
//! only when something is broken.
#![cfg(unix)]

use diskdb::storage::rocksdb_storage::RocksDBStorage;
use diskdb::{Config, OptimizedServer, Result, Server};
use std::io::{BufRead, BufReader as StdBufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

mod common;

/// Upper bound for anything that should happen promptly.
const DEADLINE: Duration = Duration::from_secs(60);

/// Grace period for tests in which every connection must close by itself.
const NO_ABORT_SECS: u64 = 3600;

#[derive(Clone, Copy, Debug)]
enum Kind {
    Basic,
    Optimized,
}

const KINDS: [Kind; 2] = [Kind::Basic, Kind::Optimized];

/// A directory with a short path. Socket paths are limited to about 100
/// bytes, and the default temporary directory on macOS is already long.
fn short_dir() -> TempDir {
    tempfile::Builder::new().prefix("dk").tempdir_in("/tmp").unwrap()
}

fn mode_of(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

fn is_socket(path: &Path) -> bool {
    std::fs::symlink_metadata(path).map(|m| m.file_type().is_socket()).unwrap_or(false)
}

/// A server running in this process.
struct Running {
    dir: TempDir,
    socket: PathBuf,
    /// `None` when TCP is disabled.
    port: Option<u16>,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<Result<()>>,
}

impl Running {
    async fn shut_down(self) -> (TempDir, PathBuf, Option<u16>) {
        self.shutdown.send(()).expect("the server stopped before it was told to");
        timeout(DEADLINE, self.task)
            .await
            .expect("the server did not stop after the signal")
            .expect("the server task panicked")
            .expect("shutdown failed");
        (self.dir, self.socket, self.port)
    }
}

fn config_in(dir: &Path) -> Config {
    Config {
        server_port: 0,
        database_path: dir.join("db"),
        unix_socket_path: Some(dir.join("s.sock")),
        shutdown_timeout_secs: NO_ABORT_SECS,
        ..Config::default()
    }
}

/// Bind a server of the given kind, or return why it could not be bound.
async fn try_start_in(kind: Kind, dir: TempDir, config: Config) -> std::result::Result<Running, (TempDir, String)> {
    let socket = config.unix_socket_path.clone().expect("these tests always configure a socket");
    let storage = Arc::new(RocksDBStorage::new(&config.database_path).unwrap());
    let (shutdown, signal) = oneshot::channel::<()>();
    let signal = async move {
        let _ = signal.await;
    };
    let (port, task) = match kind {
        Kind::Basic => match Server::new(config, storage).unwrap().bind().await {
            Ok(bound) => {
                assert_eq!(bound.unix_socket_path(), Some(socket.as_path()));
                (bound.local_addr().map(|a| a.port()), tokio::spawn(bound.serve_with_shutdown(signal)))
            }
            Err(e) => return Err((dir, e.to_string())),
        },
        Kind::Optimized => match OptimizedServer::new(config, storage).unwrap().bind().await {
            Ok(bound) => {
                assert_eq!(bound.unix_socket_path(), Some(socket.as_path()));
                (bound.local_addr().map(|a| a.port()), tokio::spawn(bound.serve_with_shutdown(signal)))
            }
            Err(e) => return Err((dir, e.to_string())),
        },
    };
    Ok(Running { dir, socket, port, shutdown, task })
}

async fn start(kind: Kind, configure: impl FnOnce(&mut Config)) -> Running {
    let dir = short_dir();
    let mut config = config_in(dir.path());
    configure(&mut config);
    match try_start_in(kind, dir, config).await {
        Ok(running) => running,
        Err((_, e)) => panic!("{:?}: cannot start: {}", kind, e),
    }
}

/// A line-protocol client over any stream.
struct Client<S> {
    stream: BufReader<S>,
}

impl Client<UnixStream> {
    async fn unix(path: &Path) -> Self {
        let stream = UnixStream::connect(path)
            .await
            .unwrap_or_else(|e| panic!("cannot connect to {}: {}", path.display(), e));
        Self { stream: BufReader::new(stream) }
    }
}

impl Client<TcpStream> {
    async fn tcp(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.set_nodelay(true).unwrap();
        Self { stream: BufReader::new(stream) }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Client<S> {
    async fn send(&mut self, data: &[u8]) {
        timeout(DEADLINE, self.stream.get_mut().write_all(data))
            .await
            .expect("timed out sending a request")
            .unwrap();
    }

    /// Read one reply line; `None` means the connection is closed.
    async fn read_line(&mut self) -> Option<String> {
        let mut line = String::new();
        let n = timeout(DEADLINE, self.stream.read_line(&mut line))
            .await
            .expect("timed out waiting for a reply")
            .unwrap_or(0);
        (n > 0).then(|| line.trim_end().to_string())
    }

    async fn command(&mut self, cmd: &str) -> String {
        self.send(format!("{}\n", cmd).as_bytes()).await;
        self.read_line().await.expect("server closed the connection")
    }

    /// Wait for the server to close the connection cleanly and return what
    /// it sent first.
    async fn read_until_eof(&mut self) -> Vec<u8> {
        let mut rest = Vec::new();
        timeout(DEADLINE, self.stream.read_to_end(&mut rest))
            .await
            .expect("the server did not close the connection")
            .expect("the connection was reset instead of closed");
        rest
    }
}

// ---------------------------------------------------------------------------
// Serving
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn commands_round_trip_over_the_socket_and_tcp_sees_the_same_data() {
    for kind in KINDS {
        let server = start(kind, |_| {}).await;
        let port = server.port.expect("TCP is on by default");
        assert!(is_socket(&server.socket), "{:?}", kind);

        let mut unix = Client::unix(&server.socket).await;
        let mut tcp = Client::tcp(port).await;

        assert_eq!(unix.command("PING").await, "PONG", "{:?}", kind);
        assert_eq!(tcp.command("PING").await, "PONG", "{:?}", kind);

        // Written over one, read over the other, in both directions.
        assert_eq!(unix.command("SET from-unix one").await, "OK", "{:?}", kind);
        assert_eq!(tcp.command("GET from-unix").await, "one", "{:?}", kind);
        assert_eq!(tcp.command("SET from-tcp two").await, "OK", "{:?}", kind);
        assert_eq!(unix.command("GET from-tcp").await, "two", "{:?}", kind);

        // Other data types and errors work as they do over TCP.
        assert_eq!(unix.command("LPUSH list a b").await, "2", "{:?}", kind);
        assert_eq!(tcp.command("TYPE list").await, "list", "{:?}", kind);
        assert!(unix.command("NOSUCHCOMMAND").await.starts_with("ERROR"), "{:?}", kind);

        // Requests written at once are answered in order.
        let mut batch = String::new();
        for i in 0..150 {
            batch.push_str(&format!("SET key{} value{}\nGET key{}\n", i, i, i));
        }
        unix.send(batch.as_bytes()).await;
        for i in 0..150 {
            assert_eq!(unix.read_line().await.as_deref(), Some("OK"), "{:?}", kind);
            assert_eq!(unix.read_line().await, Some(format!("value{}", i)), "{:?}", kind);
        }

        server.shut_down().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn many_unix_clients_are_served_at_once() {
    for kind in KINDS {
        let server = start(kind, |_| {}).await;
        let mut tasks = Vec::new();
        for client_id in 0..8 {
            let socket = server.socket.clone();
            tasks.push(tokio::spawn(async move {
                let mut client = Client::unix(&socket).await;
                for i in 0..50 {
                    assert_eq!(client.command(&format!("INCR counter:{}", i % 5)).await.is_empty(), false);
                    assert_eq!(client.command(&format!("SET c{}:{} v", client_id, i)).await, "OK");
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let mut client = Client::unix(&server.socket).await;
        for i in 0..5 {
            assert_eq!(client.command(&format!("GET counter:{}", i)).await, "80", "{:?}", kind);
        }
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// Disabling TCP
// ---------------------------------------------------------------------------

/// Wait for a server started with `start()` or `start_with_shutdown()`,
/// which do not report when they are bound. The path is in a directory only
/// this test uses, so whatever answers there is the server under test.
async fn connect_when_ready(path: &Path) -> Client<UnixStream> {
    let start = Instant::now();
    loop {
        if let Ok(stream) = UnixStream::connect(path).await {
            return Client { stream: BufReader::new(stream) };
        }
        assert!(start.elapsed() < DEADLINE, "nothing listens on {}", path.display());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_off_serves_only_the_socket() {
    for kind in KINDS {
        let server = start(kind, |c| c.tcp_enabled = false).await;
        assert_eq!(server.port, None, "{:?}: a TCP address was reported with TCP off", kind);

        let mut client = Client::unix(&server.socket).await;
        assert_eq!(client.command("SET k v").await, "OK", "{:?}", kind);
        assert_eq!(client.command("GET k").await, "v", "{:?}", kind);
        server.shut_down().await;
    }
}

/// `start_with_shutdown` and `start` keep their signatures and serve the
/// socket; with TCP off the address is known before the server binds.
#[tokio::test(flavor = "multi_thread")]
async fn start_and_start_with_shutdown_serve_the_socket() {
    for kind in KINDS {
        // start_with_shutdown: serves, then stops and removes the socket.
        let dir = short_dir();
        let config = Config { tcp_enabled: false, ..config_in(dir.path()) };
        let socket = config.unix_socket_path.clone().unwrap();
        let storage = Arc::new(RocksDBStorage::new(&config.database_path).unwrap());
        let (shutdown, signal) = oneshot::channel::<()>();
        let signal = async move {
            let _ = signal.await;
        };
        let task: JoinHandle<Result<()>> = match kind {
            Kind::Basic => {
                let server = Server::new(config, storage).unwrap();
                tokio::spawn(async move { server.start_with_shutdown(signal).await })
            }
            Kind::Optimized => {
                let server = OptimizedServer::new(config, storage).unwrap();
                tokio::spawn(async move { server.start_with_shutdown(signal).await })
            }
        };
        let mut client = connect_when_ready(&socket).await;
        assert_eq!(client.command("SET k v").await, "OK", "{:?}", kind);
        shutdown.send(()).unwrap();
        timeout(DEADLINE, task).await.expect("did not stop").unwrap().unwrap();
        assert!(client.read_until_eof().await.is_empty(), "{:?}", kind);
        assert!(!socket.exists(), "{:?}: the socket file was left behind", kind);

        // start: does not return on its own.
        let dir = short_dir();
        let config = Config { tcp_enabled: false, ..config_in(dir.path()) };
        let socket = config.unix_socket_path.clone().unwrap();
        let storage = Arc::new(RocksDBStorage::new(&config.database_path).unwrap());
        let task: JoinHandle<Result<()>> = match kind {
            Kind::Basic => {
                let server = Server::new(config, storage).unwrap();
                tokio::spawn(async move { server.start().await })
            }
            Kind::Optimized => {
                let server = OptimizedServer::new(config, storage).unwrap();
                tokio::spawn(async move { server.start().await })
            }
        };
        let mut client = connect_when_ready(&socket).await;
        for i in 0..50 {
            assert_eq!(client.command(&format!("SET k{} v", i)).await, "OK", "{:?}", kind);
        }
        assert!(!task.is_finished(), "{:?}: start() returned on its own", kind);
        task.abort();
        let _ = task.await;
    }
}

#[tokio::test]
async fn tcp_off_without_a_socket_is_rejected() {
    let dir = short_dir();
    let config = Config {
        tcp_enabled: false,
        unix_socket_path: None,
        ..config_in(dir.path())
    };
    let err = config.validate_listeners().expect_err("a config with no listener was accepted");
    assert!(err.to_string().contains("nothing to listen on"), "unexpected error: {}", err);

    let storage = Arc::new(RocksDBStorage::new(&config.database_path).unwrap());
    let err = Server::new(config.clone(), storage.clone()).unwrap().bind().await.err().expect("Server bound nothing");
    assert!(err.to_string().contains("nothing to listen on"), "unexpected error: {}", err);
    let err = OptimizedServer::new(config, storage).unwrap().start().await.expect_err("OptimizedServer started");
    assert!(err.to_string().contains("nothing to listen on"), "unexpected error: {}", err);
}

// ---------------------------------------------------------------------------
// Permissions
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn socket_has_the_configured_mode() {
    assert_eq!(Config::default().unix_socket_mode, 0o600);
    for kind in KINDS {
        let server = start(kind, |_| {}).await;
        assert_eq!(mode_of(&server.socket), 0o600, "{:?}: default mode", kind);
        server.shut_down().await;

        // Looser than any usual umask would allow, to show the mode is set
        // explicitly rather than inherited.
        for mode in [0o660, 0o666, 0o700] {
            let server = start(kind, |c| c.unix_socket_mode = mode).await;
            assert_eq!(mode_of(&server.socket), mode, "{:?}: mode {:o}", kind, mode);
            let mut client = Client::unix(&server.socket).await;
            assert_eq!(client.command("PING").await, "PONG", "{:?}", kind);
            server.shut_down().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn binding_leaves_nothing_else_in_the_directory() {
    let server = start(Kind::Basic, |_| {}).await;
    let mut names: Vec<String> = std::fs::read_dir(server.dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["db", "s.sock"], "the temporary directory used for binding was left behind");
    server.shut_down().await;
}

// ---------------------------------------------------------------------------
// Existing files at the socket path
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn stale_socket_is_replaced() {
    for kind in KINDS {
        let dir = short_dir();
        let config = config_in(dir.path());
        let socket = config.unix_socket_path.clone().unwrap();
        // A socket file whose listener is gone, as a killed server leaves.
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        assert!(is_socket(&socket));
        // Another test may be spawning a child process at this moment. Between
        // its fork and exec the child holds a copy of the listener, so the
        // socket can accept for an instant after the drop above. Wait that out.
        let mut dead = false;
        for _ in 0..200 {
            if std::os::unix::net::UnixStream::connect(&socket).is_err() {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(dead, "the stale socket still accepts connections");

        let server = match try_start_in(kind, dir, config).await {
            Ok(server) => server,
            Err((_, e)) => panic!("{:?}: a stale socket prevented startup: {}", kind, e),
        };
        let mut client = Client::unix(&server.socket).await;
        assert_eq!(client.command("PING").await, "PONG", "{:?}", kind);
        assert_eq!(mode_of(&server.socket), 0o600, "{:?}", kind);
        server.shut_down().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn live_socket_is_refused_and_left_intact() {
    for kind in KINDS {
        let first = start(kind, |_| {}).await;
        let mut client = Client::unix(&first.socket).await;
        assert_eq!(client.command("SET owner first").await, "OK", "{:?}", kind);

        // A second server, with its own database, asks for the same path.
        let other = short_dir();
        let config = Config {
            unix_socket_path: Some(first.socket.clone()),
            ..config_in(other.path())
        };
        let error = match try_start_in(kind, other, config).await {
            Ok(_) => panic!("{:?}: a second server took over a socket in use", kind),
            Err((_, error)) => error,
        };
        assert!(error.contains("already in use"), "{:?}: unexpected error: {}", kind, error);
        assert!(error.contains(first.socket.to_str().unwrap()), "{:?}: the error does not name the path: {}", kind, error);

        // The first server is untouched: old and new connections work.
        assert!(is_socket(&first.socket), "{:?}", kind);
        assert_eq!(client.command("GET owner").await, "first", "{:?}", kind);
        let mut fresh = Client::unix(&first.socket).await;
        assert_eq!(fresh.command("GET owner").await, "first", "{:?}", kind);
        first.shut_down().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn path_that_is_not_a_socket_is_refused_and_left_intact() {
    for kind in KINDS {
        // A regular file.
        let dir = short_dir();
        let config = config_in(dir.path());
        let path = config.unix_socket_path.clone().unwrap();
        std::fs::write(&path, b"precious").unwrap();
        let (_dir, error) = try_start_in(kind, dir, config).await.err().expect("started on top of a regular file");
        assert!(error.contains("not a socket"), "{:?}: unexpected error: {}", kind, error);
        assert_eq!(std::fs::read(&path).unwrap(), b"precious", "{:?}: the file was changed", kind);

        // A directory with something in it.
        let dir = short_dir();
        let config = config_in(dir.path());
        let path = config.unix_socket_path.clone().unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), b"precious").unwrap();
        let (_dir, error) = try_start_in(kind, dir, config).await.err().expect("started on top of a directory");
        assert!(error.contains("not a socket"), "{:?}: unexpected error: {}", kind, error);
        assert_eq!(std::fs::read(path.join("inside")).unwrap(), b"precious", "{:?}", kind);

        // A symbolic link, even one that points at nothing.
        let dir = short_dir();
        let config = config_in(dir.path());
        let path = config.unix_socket_path.clone().unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &path).unwrap();
        let (_dir, error) = try_start_in(kind, dir, config).await.err().expect("started on top of a symbolic link");
        assert!(error.contains("not a socket"), "{:?}: unexpected error: {}", kind, error);
        assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_symlink(), "{:?}", kind);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn over_long_or_unusable_paths_are_clear_errors() {
    for kind in KINDS {
        // Longer than any platform's socket address.
        let dir = short_dir();
        let long = dir.path().join("x".repeat(200));
        let config = Config { unix_socket_path: Some(long.clone()), ..config_in(dir.path()) };
        let (_dir, error) = try_start_in(kind, dir, config).await.err().expect("bound an over-long path");
        assert!(error.contains("too long"), "{:?}: unexpected error: {}", kind, error);
        assert!(!long.exists(), "{:?}", kind);

        // A directory that does not exist.
        let dir = short_dir();
        let missing = dir.path().join("no-such-dir").join("s.sock");
        let config = Config { unix_socket_path: Some(missing.clone()), ..config_in(dir.path()) };
        let (_dir, error) = try_start_in(kind, dir, config).await.err().expect("bound in a missing directory");
        assert!(error.contains("Cannot create Unix socket"), "{:?}: unexpected error: {}", kind, error);
        assert!(error.contains("no-such-dir"), "{:?}: unexpected error: {}", kind, error);
    }
}

// ---------------------------------------------------------------------------
// Shutdown, limits
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_removes_the_socket_and_closes_idle_unix_connections() {
    for kind in KINDS {
        let server = start(kind, |_| {}).await;
        let port = server.port.unwrap();

        let mut served = Client::unix(&server.socket).await;
        assert_eq!(served.command("SET k v").await, "OK", "{:?}", kind);
        let mut tcp = Client::tcp(port).await;
        assert_eq!(tcp.command("GET k").await, "v", "{:?}", kind);

        let (_dir, socket, _) = server.shut_down().await;

        assert!(served.read_until_eof().await.is_empty(), "{:?}", kind);
        assert!(tcp.read_until_eof().await.is_empty(), "{:?}", kind);
        assert!(
            std::fs::symlink_metadata(&socket).is_err(),
            "{:?}: the socket file is still there after shutdown",
            kind
        );
        let err = UnixStream::connect(&socket).await.expect_err("connected after shutdown");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{:?}: {}", kind, err);
    }
}

/// A command already received when shutdown starts is answered over the
/// Unix socket too, and the data is on disk afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn acknowledged_unix_writes_are_present_after_shutdown() {
    for kind in KINDS {
        let server = start(kind, |_| {}).await;
        let mut client = Client::unix(&server.socket).await;
        for i in 0..100 {
            assert_eq!(client.command(&format!("SET key:{} value-{}", i, i)).await, "OK", "{:?}", kind);
        }
        let (dir, _, _) = server.shut_down().await;
        assert!(client.read_until_eof().await.is_empty(), "{:?}", kind);

        let storage = RocksDBStorage::new(dir.path().join("db")).unwrap();
        for i in 0..100 {
            use diskdb::storage::Storage;
            let value = storage.get(&format!("key:{}", i)).await.unwrap();
            assert_eq!(
                value,
                Some(diskdb::data_types::DataType::String(format!("value-{}", i))),
                "{:?}: key {}",
                kind,
                i
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_does_not_remove_a_file_that_replaced_the_socket() {
    let server = start(Kind::Basic, |_| {}).await;
    // Someone else removed the socket and put their own file there.
    std::fs::remove_file(&server.socket).unwrap();
    std::fs::write(&server.socket, b"not ours").unwrap();

    let (_dir, socket, _) = server.shut_down().await;
    assert_eq!(std::fs::read(&socket).unwrap(), b"not ours");
}

#[tokio::test(flavor = "multi_thread")]
async fn line_limit_applies_to_unix_connections() {
    for kind in KINDS {
        let server = start(kind, |c| c.max_line_bytes = 1024).await;
        let mut client = Client::unix(&server.socket).await;

        let prefix = "SET k ";
        let at_limit = format!("{}{}", prefix, "v".repeat(1024 - prefix.len()));
        assert_eq!(client.command(&at_limit).await, "OK", "{:?}", kind);

        let reply = client.command(&format!("{}v", at_limit)).await;
        assert_eq!(reply, "ERROR: Protocol error: line exceeds 1024 bytes", "{:?}", kind);
        assert_eq!(client.read_line().await, None, "{:?}: connection stayed open after an over-long line", kind);

        // A line with no newline at all is rejected without waiting for one.
        let mut flood = Client::unix(&server.socket).await;
        flood.send(&vec![b'x'; 64 * 1024]).await;
        assert_eq!(
            flood.read_line().await.as_deref(),
            Some("ERROR: Protocol error: line exceeds 1024 bytes"),
            "{:?}",
            kind
        );

        let mut other = Client::unix(&server.socket).await;
        assert_eq!(other.command("GET k").await.len(), 1024 - prefix.len(), "{:?}", kind);
        server.shut_down().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_timeout_applies_to_unix_connections() {
    for kind in KINDS {
        let server = start(kind, |c| c.idle_timeout_secs = 1).await;
        let mut client = Client::unix(&server.socket).await;
        assert_eq!(client.command("PING").await, "PONG", "{:?}", kind);
        // Send nothing: the server closes the connection after about a
        // second. Only the upper bound of `DEADLINE` is checked.
        assert_eq!(client.read_line().await, None, "{:?}: idle connection was not closed", kind);
        server.shut_down().await;
    }
}

/// One `max_connections` limit covers both listeners.
#[tokio::test(flavor = "multi_thread")]
async fn connection_limit_is_shared_between_tcp_and_the_socket() {
    for kind in KINDS {
        let server = start(kind, |c| c.max_connections = 1).await;
        let port = server.port.unwrap();

        // The TCP client has been answered, so it holds the only slot.
        let mut tcp = Client::tcp(port).await;
        assert_eq!(tcp.command("PING").await, "PONG", "{:?}", kind);

        // The Unix client is accepted and dropped without a reply.
        let mut unix = Client::unix(&server.socket).await;
        let _ = unix.stream.get_mut().write_all(b"PING\n").await;
        assert_eq!(unix.read_line().await, None, "{:?}: served beyond the connection limit", kind);

        // And the other way round once the slot is free. The server frees
        // it when it notices the TCP client is gone, so retry until then.
        drop(tcp);
        let start = Instant::now();
        let mut unix = loop {
            let mut unix = Client::unix(&server.socket).await;
            let _ = unix.stream.get_mut().write_all(b"PING\n").await;
            if unix.read_line().await.as_deref() == Some("PONG") {
                break unix;
            }
            assert!(start.elapsed() < DEADLINE, "{:?}: the slot was never freed", kind);
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let mut tcp = Client::tcp(port).await;
        let _ = tcp.stream.get_mut().write_all(b"PING\n").await;
        assert_eq!(tcp.read_line().await, None, "{:?}: served beyond the connection limit", kind);
        assert_eq!(unix.command("PING").await, "PONG", "{:?}", kind);

        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// The binary
// ---------------------------------------------------------------------------

/// Kills the process when dropped, so a failing assertion leaves nothing behind.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl KillOnDrop {
    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .arg(format!("-{}", name))
            .arg(self.0.id().to_string())
            .status()
            .expect("cannot run the kill command");
        assert!(status.success(), "kill -{} failed: {}", name, status);
    }

    /// Wait for the process to exit on its own; returns its exit code and
    /// what it wrote to stderr.
    fn wait_for_exit(&mut self) -> (Option<i32>, String) {
        let start = Instant::now();
        let status = loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                break status;
            }
            assert!(start.elapsed() < DEADLINE, "the server was still running after {:?}", DEADLINE);
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut stderr = String::new();
        if let Some(mut pipe) = self.0.stderr.take() {
            pipe.read_to_string(&mut stderr).unwrap();
        }
        (status.code(), stderr)
    }
}

fn server_command(db_path: &Path, env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
    command
        .env("DISKDB_PATH", db_path)
        .env("DISKDB_PORT", "0")
        .env_remove("DISKDB_BIND")
        .env_remove("DISKDB_TCP")
        .env_remove("DISKDB_UNIX_SOCKET")
        .env_remove("DISKDB_UNIX_SOCKET_PERM")
        .env_remove("DISKDB_USE_TLS")
        .env_remove("DISKDB_SYNC")
        .env_remove("DISKDB_SHUTDOWN_TIMEOUT")
        .env_remove("DISKDB_MAX_LINE_BYTES")
        .env_remove("DISKDB_IDLE_TIMEOUT")
        .env_remove("DISKDB_MAX_CONNECTIONS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    command
}

/// A blocking line-protocol client over any stream.
struct WireClient<S: Read + Write> {
    reader: StdBufReader<S>,
}

impl<S: Read + Write> WireClient<S> {
    fn send(&mut self, cmd: &str) {
        self.reader.get_mut().write_all(format!("{}\n", cmd).as_bytes()).unwrap();
    }

    fn read_line(&mut self) -> Option<String> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).unwrap();
        (n > 0).then(|| line.trim_end().to_string())
    }

    fn command(&mut self, cmd: &str) -> String {
        self.send(cmd);
        self.read_line().unwrap_or_else(|| panic!("server closed the connection after {:?}", cmd))
    }
}

fn wire_unix(path: &Path) -> WireClient<std::os::unix::net::UnixStream> {
    let stream = std::os::unix::net::UnixStream::connect(path).unwrap();
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    stream.set_write_timeout(Some(DEADLINE)).unwrap();
    WireClient { reader: StdBufReader::new(stream) }
}

fn wire_tcp(port: u16) -> WireClient<std::net::TcpStream> {
    let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    stream.set_write_timeout(Some(DEADLINE)).unwrap();
    WireClient { reader: StdBufReader::new(stream) }
}

#[test]
fn binary_serves_the_socket_and_tcp_and_removes_the_socket_on_sigterm() {
    let dir = short_dir();
    let db_path = dir.path().join("db");
    let socket = dir.path().join("s.sock");

    let mut server = KillOnDrop(
        server_command(&db_path, &[("DISKDB_UNIX_SOCKET", socket.to_str().unwrap())]).spawn().unwrap(),
    );
    let listening = common::wait_for_listeners(&mut server.0, 2, DEADLINE);
    let tcp_addr = listening.tcp.expect("no `listening tcp` line");
    assert!(tcp_addr.ip().is_loopback());
    assert_ne!(tcp_addr.port(), 0, "the real port must be reported");
    assert_eq!(listening.unix.as_deref(), Some(socket.as_path()), "no `listening unix` line");
    assert_eq!(mode_of(&socket), 0o600);

    let mut unix = wire_unix(&socket);
    let mut tcp = wire_tcp(tcp_addr.port());
    for i in 0..100 {
        assert_eq!(unix.command(&format!("SET bin:{} value-{}", i, i)), "OK");
    }
    assert_eq!(tcp.command("GET bin:99"), "value-99");

    // Both clients stay connected and idle across the signal.
    server.signal("TERM");
    let (code, stderr) = server.wait_for_exit();
    assert_eq!(code, Some(0), "expected exit code 0; stderr: {}", stderr);
    assert_eq!(unix.read_line(), None, "the idle Unix connection was not closed");
    assert_eq!(tcp.read_line(), None, "the idle TCP connection was not closed");
    assert!(std::fs::symlink_metadata(&socket).is_err(), "the socket file was left behind");

    // Restart on the same paths, this time without TCP.
    let mut server = KillOnDrop(
        server_command(
            &db_path,
            &[("DISKDB_UNIX_SOCKET", socket.to_str().unwrap()), ("DISKDB_TCP", "off"), ("DISKDB_UNIX_SOCKET_PERM", "660")],
        )
        .spawn()
        .unwrap(),
    );
    let listening = common::wait_for_listeners(&mut server.0, 1, DEADLINE);
    assert_eq!(listening.tcp, None, "a TCP listener was reported with DISKDB_TCP=off");
    assert_eq!(listening.unix.as_deref(), Some(socket.as_path()));
    assert_eq!(mode_of(&socket), 0o660);
    let mut unix = wire_unix(&socket);
    for i in 0..100 {
        assert_eq!(unix.command(&format!("GET bin:{}", i)), format!("value-{}", i));
    }

    server.signal("INT");
    let (code, stderr) = server.wait_for_exit();
    assert_eq!(code, Some(0), "expected exit code 0; stderr: {}", stderr);
    assert!(std::fs::symlink_metadata(&socket).is_err(), "the socket file was left behind");
}

/// A server that was killed leaves its socket file behind; the next start
/// replaces it.
#[test]
fn binary_replaces_the_socket_of_a_killed_server() {
    let dir = short_dir();
    let db_path = dir.path().join("db");
    let socket = dir.path().join("s.sock");
    let env = [("DISKDB_UNIX_SOCKET", socket.to_str().unwrap()), ("DISKDB_TCP", "off")];

    let mut server = KillOnDrop(server_command(&db_path, &env).spawn().unwrap());
    common::wait_for_listeners(&mut server.0, 1, DEADLINE);
    assert_eq!(wire_unix(&socket).command("SET survivor yes"), "OK");
    drop(server); // SIGKILL: no cleanup runs.
    assert!(is_socket(&socket), "a killed server cannot have removed its socket");

    let mut server = KillOnDrop(server_command(&db_path, &env).spawn().unwrap());
    common::wait_for_listeners(&mut server.0, 1, DEADLINE);
    assert_eq!(wire_unix(&socket).command("GET survivor"), "yes");
}

#[test]
fn binary_refuses_a_socket_that_is_in_use_and_leaves_it_intact() {
    let dir = short_dir();
    let socket = dir.path().join("s.sock");
    let env = [("DISKDB_UNIX_SOCKET", socket.to_str().unwrap()), ("DISKDB_TCP", "off")];

    let mut first = KillOnDrop(server_command(&dir.path().join("db1"), &env).spawn().unwrap());
    common::wait_for_listeners(&mut first.0, 1, DEADLINE);
    assert_eq!(wire_unix(&socket).command("SET owner first"), "OK");

    let mut second = KillOnDrop(server_command(&dir.path().join("db2"), &env).spawn().unwrap());
    let (code, stderr) = second.wait_for_exit();
    assert_eq!(code, Some(1), "stderr: {}", stderr);
    assert!(stderr.contains("already in use"), "stderr: {}", stderr);

    assert_eq!(wire_unix(&socket).command("GET owner"), "first");
}

#[test]
fn binary_rejects_bad_listener_settings_at_startup() {
    let dir = short_dir();
    let socket = dir.path().join("s.sock");
    let socket = socket.to_str().unwrap();
    let cases: [(&[(&str, &str)], &str); 6] = [
        (&[("DISKDB_TCP", "off")], "nothing to listen on"),
        (&[("DISKDB_TCP", "false")], "nothing to listen on"),
        (&[("DISKDB_TCP", "0")], "nothing to listen on"),
        (&[("DISKDB_TCP", "maybe"), ("DISKDB_UNIX_SOCKET", socket)], "DISKDB_TCP"),
        (&[("DISKDB_UNIX_SOCKET", socket), ("DISKDB_UNIX_SOCKET_PERM", "rw-------")], "DISKDB_UNIX_SOCKET_PERM"),
        (&[("DISKDB_UNIX_SOCKET", socket), ("DISKDB_UNIX_SOCKET_PERM", "688")], "DISKDB_UNIX_SOCKET_PERM"),
    ];
    for (env, expected) in cases {
        let db_path = dir.path().join("db");
        let mut server = KillOnDrop(server_command(&db_path, env).spawn().unwrap());
        let (code, stderr) = server.wait_for_exit();
        assert_eq!(code, Some(2), "{:?}: stderr: {}", env, stderr);
        assert!(stderr.contains(expected), "{:?}: stderr {:?} should mention {:?}", env, stderr, expected);
        // Rejected before anything was created.
        assert!(!db_path.exists(), "{:?}: the database was opened", env);
        assert!(!Path::new(socket).exists(), "{:?}: a socket was created", env);
    }
}

/// `MULTI`/`EXEC` and `WATCH` over the Unix socket, with the other
/// connection on TCP, on both servers.
#[tokio::test(flavor = "multi_thread")]
async fn transactions_work_over_the_socket() {
    for kind in KINDS {
        let server = start(kind, |_| {}).await;
        let mut unix = Client::unix(&server.socket).await;
        let mut tcp = Client::tcp(server.port.expect("TCP is on by default")).await;

        assert_eq!(unix.command("MULTI").await, "OK", "{:?}", kind);
        assert_eq!(unix.command("RPUSH jobs a b").await, "QUEUED", "{:?}", kind);
        assert_eq!(unix.command("LLEN jobs").await, "QUEUED", "{:?}", kind);
        assert_eq!(tcp.command("EXISTS jobs").await, "0", "{:?}", kind);
        unix.send(b"EXEC\n").await;
        assert_eq!(unix.read_line().await.as_deref(), Some("2"), "{:?}", kind);
        assert_eq!(unix.read_line().await.as_deref(), Some("2"), "{:?}", kind);
        assert_eq!(tcp.command("LLEN jobs").await, "2", "{:?}", kind);

        // RESP, written at once.
        unix.send(b"*1\r\n$5\r\nMULTI\r\n*2\r\n$4\r\nLPOP\r\n$4\r\njobs\r\n*1\r\n$4\r\nPING\r\n*1\r\n$4\r\nEXEC\r\n").await;
        for expected in ["+OK", "+QUEUED", "+QUEUED", "*2", "$1", "a", "+PONG"] {
            assert_eq!(unix.read_line().await.as_deref(), Some(expected), "{:?}", kind);
        }

        // Watched over the socket, written over TCP.
        assert_eq!(unix.command("WATCH jobs").await, "OK", "{:?}", kind);
        assert_eq!(tcp.command("RPUSH jobs c").await, "2", "{:?}", kind);
        assert_eq!(unix.command("MULTI").await, "OK", "{:?}", kind);
        assert_eq!(unix.command("DEL jobs").await, "QUEUED", "{:?}", kind);
        assert_eq!(unix.command("EXEC").await, "(nil)", "{:?}", kind);
        assert_eq!(tcp.command("LLEN jobs").await, "2", "{:?}", kind);

        server.shut_down().await;
    }
}

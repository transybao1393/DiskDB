//! Tests for graceful shutdown: `start_with_shutdown` on both servers and
//! SIGTERM / SIGINT handling in the binary.
//!
//! Nothing here depends on how fast the machine is. `DEADLINE` is reached
//! only when something is broken, and where a test has to act while the
//! server is in a particular state it first observes that state from the
//! client side instead of sleeping.

use async_trait::async_trait;
use diskdb::data_types::DataType;
use diskdb::storage::rocksdb_storage::RocksDBStorage;
use diskdb::storage::Storage;
use diskdb::{Config, DiskDBError, OptimizedServer, Result, Server};
use std::io::{BufRead, BufReader as StdBufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

mod common;

/// Upper bound for anything that should happen promptly. It is only reached
/// when something is broken, so it is generous for slow CI machines.
const DEADLINE: Duration = Duration::from_secs(60);

/// Size of the value used to make a server block while writing a reply. It
/// has to be larger than everything the kernel will buffer for a connection
/// whose client does not read (the client below also asks for a small
/// receive buffer).
const BLOCKING_REPLY_BYTES: usize = 24 * 1024 * 1024;
const BIG_LINE_LIMIT: usize = 32 * 1024 * 1024;

/// Grace period for tests in which every connection must close by itself:
/// far longer than `DEADLINE`, so a connection that only ends by being
/// aborted fails the test instead of passing after a delay.
const NO_ABORT_SECS: u64 = 3600;

/// Key under which every server started here stores a value unique to it.
const IDENTITY_KEY: &str = "shutdown-test:identity";

/// A value no other server has: derived from the test's own database path.
fn identity_of(db_path: &Path) -> String {
    db_path
        .display()
        .to_string()
        .chars()
        .map(|c| if c.is_whitespace() { '_' } else { c })
        .collect()
}

/// True if the server whose database is `db_path` still accepts connections
/// on `port`.
///
/// A refused connection is the usual proof that it does not. But once a
/// server has closed its listener the operating system may hand the port to
/// another process, such as a server started by a test running in parallel,
/// so a successful connect alone proves nothing. In that case whatever
/// answers is asked for the identity stored when the server was started.
/// Something that accepts the connection and never answers counts as still
/// listening: that is what a listener nobody serves any more looks like.
fn still_serving(port: u16, db_path: &Path) -> bool {
    let Ok(stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    // macOS reports EINVAL here for a connection the peer has already reset,
    // which is what a listener closing with this connection still in its
    // queue does.
    if stream.set_read_timeout(Some(DEADLINE)).is_err() || stream.set_write_timeout(Some(DEADLINE)).is_err() {
        return false;
    }
    let mut reader = StdBufReader::new(stream);
    if reader.get_mut().write_all(format!("GET {}\n", IDENTITY_KEY).as_bytes()).is_err() {
        return false;
    }
    let mut line = String::new();
    match reader.read_line(&mut line) {
        // End of stream (an empty line) is not this server either.
        Ok(_) => line.trim_end() == identity_of(db_path),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => true,
        Err(_) => false,
    }
}

/// `still_serving` for async tests.
async fn still_serving_async(port: u16, db_path: &Path) -> bool {
    let db_path = db_path.to_path_buf();
    tokio::task::spawn_blocking(move || still_serving(port, &db_path)).await.unwrap()
}

fn string(value: &str) -> DataType {
    DataType::String(value.to_string())
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Basic,
    Optimized,
}

const KINDS: [Kind; 2] = [Kind::Basic, Kind::Optimized];

/// A server running in this process that can be told to shut down.
struct Running {
    _dir: TempDir,
    db_path: PathBuf,
    port: u16,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<Result<()>>,
}

impl Running {
    /// Signal shutdown and return what `serve_with_shutdown` returned. The
    /// server and its storage handle have been dropped when this returns.
    async fn shut_down(self) -> (TempDir, PathBuf, u16, Result<()>) {
        self.shutdown.send(()).expect("the server stopped before it was told to");
        let result = timeout(DEADLINE, self.task)
            .await
            .expect("serve_with_shutdown did not return after the signal")
            .expect("the server task panicked");
        (self._dir, self.db_path, self.port, result)
    }
}

/// Start a server of the given kind on top of `storage`, on a port assigned
/// by the operating system when the listener is bound (`server_port` is 0).
/// The server owns the only long-lived reference to the storage.
async fn start_on(
    kind: Kind,
    dir: TempDir,
    config: Config,
    storage: Arc<dyn Storage>,
) -> Running {
    assert_eq!(config.server_port, 0, "tests let the operating system pick the port");
    let db_path = config.database_path.clone();
    storage.set(IDENTITY_KEY, string(&identity_of(&db_path))).await.unwrap();
    let (shutdown, signal) = oneshot::channel::<()>();
    let signal = async move {
        let _ = signal.await;
    };
    let (port, task) = match kind {
        Kind::Basic => {
            let bound = Server::new(config, storage).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            (port, tokio::spawn(bound.serve_with_shutdown(signal)))
        }
        Kind::Optimized => {
            let bound = OptimizedServer::new(config, storage).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            (port, tokio::spawn(bound.serve_with_shutdown(signal)))
        }
    };
    Running { _dir: dir, db_path, port, shutdown, task }
}

async fn start(kind: Kind, configure: impl FnOnce(&mut Config)) -> Running {
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        server_port: 0,
        database_path: dir.path().join("db"),
        shutdown_timeout_secs: NO_ABORT_SECS,
        ..Config::default()
    };
    configure(&mut config);
    let storage = Arc::new(RocksDBStorage::new(&config.database_path).unwrap());
    start_on(kind, dir, config, storage).await
}

/// Reopen a database directory in this process. RocksDB locks the directory,
/// so this fails unless every handle of the stopped server has been dropped.
fn reopen(kind: Kind, db_path: &Path) -> RocksDBStorage {
    RocksDBStorage::new(db_path).unwrap_or_else(|e| {
        panic!("{:?}: cannot reopen the database after shutdown: {}", kind, e)
    })
}

struct Client {
    stream: BufReader<TcpStream>,
}

impl Client {
    async fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.set_nodelay(true).unwrap();
        Self { stream: BufReader::new(stream) }
    }

    /// Connect with a small, fixed receive buffer, so that a reply this
    /// client does not read backs up into the server quickly.
    async fn connect_with_small_receive_buffer(port: u16) -> Self {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(64 * 1024).unwrap();
        let stream = socket.connect(([127, 0, 0, 1], port).into()).await.unwrap();
        Self { stream: BufReader::new(stream) }
    }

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

    /// Wait for the server to close the connection and return what it sent
    /// first. Panics unless the close is a clean end of stream.
    async fn read_until_eof(&mut self) -> Vec<u8> {
        let mut rest = Vec::new();
        timeout(DEADLINE, self.stream.read_to_end(&mut rest))
            .await
            .expect("the server did not close the connection")
            .expect("the connection was reset instead of closed");
        rest
    }
}

/// Store a value too large for the kernel to buffer, ask for it back and
/// read only the first byte of the reply. When this returns, the server has
/// executed the command and is inside the write of a reply that cannot
/// complete until the client reads, which it never does.
async fn block_server_on_write(client: &mut Client) {
    let mut request = Vec::with_capacity(BLOCKING_REPLY_BYTES + 16);
    request.extend_from_slice(b"SET big ");
    request.resize(request.len() + BLOCKING_REPLY_BYTES, b'x');
    request.push(b'\n');
    client.send(&request).await;
    drop(request);
    assert_eq!(client.read_line().await.as_deref(), Some("OK"));

    client.send(b"GET big\n").await;
    let mut first = [0u8; 1];
    timeout(DEADLINE, client.stream.read_exact(&mut first))
        .await
        .expect("timed out waiting for the start of the reply")
        .unwrap();
    assert_eq!(first[0], b'x');
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[test]
fn default_grace_period_is_five_seconds() {
    let config = Config::default();
    assert_eq!(config.shutdown_timeout_secs, 5);
    assert_eq!(config.shutdown_timeout(), Duration::from_secs(5));
}

// ---------------------------------------------------------------------------
// In-process: Server and OptimizedServer
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_returns_ok_closes_idle_clients_and_refuses_new_connections() {
    for kind in KINDS {
        let server = start(kind, |_| {}).await;

        // One client that has been served and is now idle, and one that
        // connected but never sent anything.
        let mut served = Client::connect(server.port).await;
        assert_eq!(served.command("SET k v").await, "OK", "{:?}", kind);
        let mut silent = Client::connect(server.port).await;

        let (_dir, db_path, port, result) = server.shut_down().await;
        result.unwrap_or_else(|e| panic!("{:?}: shutdown failed: {}", kind, e));

        assert!(served.read_until_eof().await.is_empty(), "{:?}", kind);
        // The silent client may still have been in the accept queue when the
        // listener closed, in which case it is reset rather than closed.
        let mut rest = Vec::new();
        let closed = timeout(DEADLINE, silent.stream.read_to_end(&mut rest)).await;
        assert!(closed.is_ok(), "{:?}: a silent connection was left open", kind);
        assert!(rest.is_empty(), "{:?}", kind);

        assert!(
            !still_serving_async(port, &db_path).await,
            "{:?}: a connection was accepted after shutdown",
            kind
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn start_without_shutdown_keeps_running() {
    // `serve()` must not return just because nothing ever signals it. (The
    // same is checked for `start()` in unix_socket_test.rs, where the address
    // is known without binding first.)
    for kind in KINDS {
        let dir = TempDir::new().unwrap();
        let config = Config {
            server_port: 0,
            database_path: dir.path().join("db"),
            ..Config::default()
        };
        let storage = Arc::new(RocksDBStorage::new(&config.database_path).unwrap());
        let (port, task): (u16, JoinHandle<Result<()>>) = match kind {
            Kind::Basic => {
                let bound = Server::new(config, storage).unwrap().bind().await.unwrap();
                (bound.local_addr().unwrap().port(), tokio::spawn(bound.serve()))
            }
            Kind::Optimized => {
                let bound = OptimizedServer::new(config, storage).unwrap().bind().await.unwrap();
                (bound.local_addr().unwrap().port(), tokio::spawn(bound.serve()))
            }
        };

        let mut client = Client::connect(port).await;
        for i in 0..50 {
            assert_eq!(client.command(&format!("SET k{} v", i)).await, "OK", "{:?}", kind);
        }
        assert!(!task.is_finished(), "{:?}: serve() returned on its own", kind);
        task.abort();
        let _ = task.await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn acknowledged_writes_are_present_after_shutdown_and_reopen() {
    const CLIENTS: usize = 4;
    const KEYS: usize = 100;

    for kind in KINDS {
        let server = start(kind, |_| {}).await;

        // The clients stay connected, so shutdown has open connections to
        // close, each holding a handle on the storage.
        let mut clients = Vec::new();
        for c in 0..CLIENTS {
            let mut client = Client::connect(server.port).await;
            for i in 0..KEYS {
                let reply = client.command(&format!("SET c{}:k{} value-{}-{}", c, i, c, i)).await;
                assert_eq!(reply, "OK", "{:?}", kind);
            }
            clients.push(client);
        }
        // Answered immediately before the signal.
        assert_eq!(clients[0].command("SET last final").await, "OK", "{:?}", kind);

        let (_dir, db_path, _port, result) = server.shut_down().await;
        result.unwrap_or_else(|e| panic!("{:?}: shutdown failed: {}", kind, e));

        let storage = reopen(kind, &db_path);
        for c in 0..CLIENTS {
            for i in 0..KEYS {
                let key = format!("c{}:k{}", c, i);
                assert_eq!(
                    storage.get(&key).await.unwrap(),
                    Some(string(&format!("value-{}-{}", c, i))),
                    "{:?}: {} was acknowledged but is missing after shutdown",
                    kind,
                    key
                );
            }
        }
        assert_eq!(storage.get("last").await.unwrap(), Some(string("final")), "{:?}", kind);

        for mut client in clients {
            assert!(client.read_until_eof().await.is_empty(), "{:?}", kind);
        }
    }
}

/// Clients keep writing while the server shuts down. Whenever the signal
/// lands, every reply a client received must be for a write that is in the
/// database afterwards, and no write may have been executed without its
/// reply reaching the client.
#[tokio::test(flavor = "multi_thread")]
async fn writes_racing_with_shutdown_are_either_answered_and_kept_or_not_executed() {
    const WRITERS: usize = 4;
    const MAX_KEYS: usize = 1_000_000;

    for kind in KINDS {
        let server = start(kind, |_| {}).await;
        let acknowledged = Arc::new(AtomicUsize::new(0));

        let mut writers = Vec::new();
        for w in 0..WRITERS {
            let mut client = Client::connect(server.port).await;
            let acknowledged = acknowledged.clone();
            writers.push(tokio::spawn(async move {
                // One request at a time until the server closes the
                // connection. Returns how many were acknowledged.
                let mut count = 0;
                while count < MAX_KEYS {
                    let request = format!("SET w{}:k{} v{}\n", w, count, count);
                    if client.stream.get_mut().write_all(request.as_bytes()).await.is_err() {
                        break;
                    }
                    match client.read_line().await.as_deref() {
                        Some("OK") => {}
                        Some(other) => panic!("unexpected reply {:?}", other),
                        None => break,
                    }
                    count += 1;
                    acknowledged.fetch_add(1, Ordering::SeqCst);
                }
                count
            }));
        }

        // Signal once every writer is certainly in its loop.
        let start = Instant::now();
        while acknowledged.load(Ordering::SeqCst) < WRITERS * 20 {
            assert!(start.elapsed() < DEADLINE, "{:?}: writers made no progress", kind);
            tokio::task::yield_now().await;
        }
        let (_dir, db_path, _port, result) = server.shut_down().await;
        result.unwrap_or_else(|e| panic!("{:?}: shutdown failed: {}", kind, e));

        let storage = reopen(kind, &db_path);
        for (w, writer) in writers.into_iter().enumerate() {
            let count = timeout(DEADLINE, writer)
                .await
                .expect("a writer was not disconnected by the shutdown")
                .unwrap();
            assert!(count < MAX_KEYS, "{:?}: writer {} was never disconnected", kind, w);
            for i in 0..count {
                assert_eq!(
                    storage.get(&format!("w{}:k{}", w, i)).await.unwrap(),
                    Some(string(&format!("v{}", i))),
                    "{:?}: w{}:k{} was acknowledged but is missing",
                    kind,
                    w,
                    i
                );
            }
            // The request after the last acknowledged one was either never
            // executed or its reply would have been delivered.
            assert_eq!(
                storage.get(&format!("w{}:k{}", w, count)).await.unwrap(),
                None,
                "{:?}: w{}:k{} was executed but never acknowledged",
                kind,
                w,
                count
            );
        }
    }
}

/// A pipelined batch that has been fully answered is durable after the
/// shutdown that follows immediately.
///
/// That requests still in flight when the signal lands are all answered is
/// tested deterministically at the connection level, in
/// `network::optimized_connection::tests::shutdown_answers_every_request_already_received`:
/// over a real socket a test cannot know how much of a write the server has
/// read at the instant of the signal.
#[tokio::test(flavor = "multi_thread")]
async fn answered_pipeline_is_present_after_shutdown() {
    const REQUESTS: usize = 350;

    for kind in KINDS {
        let server = start(kind, |_| {}).await;
        let mut client = Client::connect(server.port).await;

        let mut batch = String::new();
        for i in 0..REQUESTS {
            batch.push_str(&format!("SET p{} v{}\n", i, i));
        }
        client.send(batch.as_bytes()).await;
        for i in 0..REQUESTS {
            assert_eq!(client.read_line().await.as_deref(), Some("OK"), "{:?}: reply {}", kind, i);
        }

        let (_dir, db_path, _port, result) = server.shut_down().await;
        result.unwrap_or_else(|e| panic!("{:?}: shutdown failed: {}", kind, e));
        assert!(client.read_until_eof().await.is_empty(), "{:?}", kind);

        let storage = reopen(kind, &db_path);
        for i in 0..REQUESTS {
            assert_eq!(
                storage.get(&format!("p{}", i)).await.unwrap(),
                Some(string(&format!("v{}", i))),
                "{:?}: p{} is missing",
                kind,
                i
            );
        }
    }
}

/// A connection the server cannot finish (it is blocked writing a reply to
/// a client that does not read) is aborted after the grace period instead
/// of holding up the shutdown.
///
/// For `Server` this can only pass if the abort works: its writes have no
/// timeout, so without the abort the shutdown would never return. For
/// `OptimizedServer` the connection's own 10 second write timeout would
/// also end it, so there the test shows only that shutdown returns.
#[tokio::test(flavor = "multi_thread")]
async fn connection_blocked_on_write_does_not_prevent_shutdown() {
    for kind in KINDS {
        let server = start(kind, |c| {
            c.max_line_bytes = BIG_LINE_LIMIT;
            c.shutdown_timeout_secs = 1;
        })
        .await;

        let mut stuck = Client::connect_with_small_receive_buffer(server.port).await;
        block_server_on_write(&mut stuck).await;
        let mut idle = Client::connect(server.port).await;
        assert_eq!(idle.command("SET small value").await, "OK", "{:?}", kind);

        let (_dir, db_path, _port, result) = server.shut_down().await;
        result.unwrap_or_else(|e| panic!("{:?}: shutdown failed: {}", kind, e));
        assert!(idle.read_until_eof().await.is_empty(), "{:?}", kind);

        // The aborted connection released its storage handle too, and what
        // was acknowledged before is there.
        let storage = reopen(kind, &db_path);
        assert_eq!(storage.get("small").await.unwrap(), Some(string("value")), "{:?}", kind);
        assert!(storage.exists("big").await.unwrap(), "{:?}", kind);
        drop(stuck);
    }
}

/// Storage that counts `flush` calls and can make them fail.
struct FlushProbe {
    inner: RocksDBStorage,
    flushes: Arc<AtomicUsize>,
    fail: bool,
}

#[async_trait]
impl Storage for FlushProbe {
    async fn get(&self, key: &str) -> Result<Option<DataType>> {
        self.inner.get(key).await
    }
    async fn set(&self, key: &str, value: DataType) -> Result<()> {
        self.inner.set(key, value).await
    }
    async fn delete(&self, key: &str) -> Result<bool> {
        self.inner.delete(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool> {
        self.inner.exists(key).await
    }
    async fn get_type(&self, key: &str) -> Result<Option<String>> {
        self.inner.get_type(key).await
    }
    async fn delete_multiple(&self, keys: &[String]) -> Result<usize> {
        self.inner.delete_multiple(keys).await
    }
    async fn exists_multiple(&self, keys: &[String]) -> Result<usize> {
        self.inner.exists_multiple(keys).await
    }
    async fn flush(&self) -> Result<()> {
        self.flushes.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(DiskDBError::Database("injected flush failure".to_string()));
        }
        self.inner.flush().await
    }
}

async fn start_with_probe(kind: Kind, fail: bool) -> (Running, Arc<AtomicUsize>) {
    let dir = TempDir::new().unwrap();
    let config = Config {
        server_port: 0,
        database_path: dir.path().join("db"),
        shutdown_timeout_secs: NO_ABORT_SECS,
        ..Config::default()
    };
    let flushes = Arc::new(AtomicUsize::new(0));
    let storage = Arc::new(FlushProbe {
        inner: RocksDBStorage::new(&config.database_path).unwrap(),
        flushes: flushes.clone(),
        fail,
    });
    (start_on(kind, dir, config, storage).await, flushes)
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_flushes_storage_once_after_the_connections_have_closed() {
    for kind in KINDS {
        let (server, flushes) = start_with_probe(kind, false).await;
        let mut client = Client::connect(server.port).await;
        assert_eq!(client.command("SET k v").await, "OK", "{:?}", kind);
        assert_eq!(flushes.load(Ordering::SeqCst), 0, "{:?}: flushed before shutdown", kind);

        let (_dir, _db_path, _port, result) = server.shut_down().await;
        result.unwrap_or_else(|e| panic!("{:?}: shutdown failed: {}", kind, e));
        assert_eq!(flushes.load(Ordering::SeqCst), 1, "{:?}", kind);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_returns_the_flush_error() {
    for kind in KINDS {
        let (server, flushes) = start_with_probe(kind, true).await;
        let mut client = Client::connect(server.port).await;
        assert_eq!(client.command("SET k v").await, "OK", "{:?}", kind);

        let (_dir, db_path, port, result) = server.shut_down().await;
        let err = result.expect_err("a failed flush was reported as a clean shutdown");
        assert!(err.to_string().contains("injected flush failure"), "{:?}: {}", kind, err);
        assert_eq!(flushes.load(Ordering::SeqCst), 1, "{:?}", kind);

        // The server has stopped all the same.
        assert!(client.read_until_eof().await.is_empty(), "{:?}", kind);
        assert!(!still_serving_async(port, &db_path).await, "{:?}", kind);
    }
}

// ---------------------------------------------------------------------------
// The binary: SIGTERM and SIGINT
// ---------------------------------------------------------------------------

/// A running `diskdb` process. It is killed when the value is dropped, so a
/// failing assertion does not leave a server behind.
struct ServerProcess {
    child: Child,
    port: u16,
    db_path: PathBuf,
}

impl ServerProcess {
    /// Start the server on a port assigned by the operating system and wait
    /// until it reports the port, which it does once the listener is bound.
    fn start(db_path: &Path, extra_env: &[(&str, &str)]) -> Self {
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
        for (name, value) in extra_env {
            command.env(name, value);
        }
        // Owned by `server` from the start, so the child is killed if waiting
        // for the port panics.
        let mut server = Self { child: command.spawn().unwrap(), port: 0, db_path: db_path.to_path_buf() };
        server.port = common::wait_for_tcp_port(&mut server.child, DEADLINE);
        // See `still_serving`.
        let identity = identity_of(db_path);
        assert_eq!(server.connect().command(&format!("SET {} {}", IDENTITY_KEY, identity)), "OK");
        server
    }

    fn connect(&self) -> WireClient {
        let stream = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        WireClient::new(stream)
    }

    /// Send a signal with the `kill` command (`name` is e.g. "TERM").
    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .arg(format!("-{}", name))
            .arg(self.child.id().to_string())
            .status()
            .expect("cannot run the kill command");
        assert!(status.success(), "kill -{} failed: {}", name, status);
    }

    /// Wait for the process to exit on its own.
    fn wait_for_exit(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < DEADLINE, "the server was still running after {:?}", DEADLINE);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stderr(&mut self) -> String {
        let mut text = String::new();
        self.child.stderr.take().unwrap().read_to_string(&mut text).unwrap();
        text
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct WireClient {
    reader: StdBufReader<std::net::TcpStream>,
}

impl WireClient {
    fn new(stream: std::net::TcpStream) -> Self {
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        stream.set_write_timeout(Some(DEADLINE)).unwrap();
        stream.set_nodelay(true).unwrap();
        Self { reader: StdBufReader::new(stream) }
    }

    fn send(&mut self, data: &[u8]) {
        self.reader.get_mut().write_all(data).unwrap();
    }

    fn read_line(&mut self) -> Option<String> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).unwrap();
        (n > 0).then(|| line.trim_end().to_string())
    }

    fn command(&mut self, cmd: &str) -> String {
        self.send(format!("{}\n", cmd).as_bytes());
        self.read_line().unwrap_or_else(|| panic!("server closed the connection after {:?}", cmd))
    }
}

/// Write keys through the real server, stop it with a signal, check the exit
/// code, restart it on the same directory and check the keys.
fn signal_shuts_down_cleanly_and_keeps_data(signal: &str) {
    const KEYS: usize = 200;
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("db");

    let no_abort = NO_ABORT_SECS.to_string();
    let mut server = ServerProcess::start(&db_path, &[("DISKDB_SHUTDOWN_TIMEOUT", &no_abort)]);
    let mut client = server.connect();
    for i in 0..KEYS {
        assert_eq!(client.command(&format!("SET sig:{} value-{}", i, i)), "OK", "SET {}", i);
    }
    // `client` stays connected and idle across the signal.
    server.signal(signal);
    let status = server.wait_for_exit();
    assert_eq!(
        status.code(),
        Some(0),
        "SIG{}: expected exit code 0, got {}; stderr: {}",
        signal,
        status,
        server.stderr()
    );
    assert_eq!(client.read_line(), None, "SIG{}: the idle connection was not closed", signal);
    assert!(
        !still_serving(server.port, &server.db_path),
        "SIG{}: the port still accepts connections",
        signal
    );

    let server = ServerProcess::start(&db_path, &[]);
    let mut client = server.connect();
    for i in 0..KEYS {
        assert_eq!(
            client.command(&format!("GET sig:{}", i)),
            format!("value-{}", i),
            "SIG{}: key {} was acknowledged but is missing after the restart",
            signal,
            i
        );
    }
}

#[test]
fn sigterm_exits_zero_and_keeps_acknowledged_writes() {
    signal_shuts_down_cleanly_and_keeps_data("TERM");
}

#[test]
fn sigint_exits_zero_and_keeps_acknowledged_writes() {
    signal_shuts_down_cleanly_and_keeps_data("INT");
}

/// Block the real server on a write, as `block_server_on_write` does.
fn block_process_on_write(server: &ServerProcess) -> WireClient {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    socket.set_recv_buffer_size(64 * 1024).unwrap();
    let addr: std::net::SocketAddr = ([127, 0, 0, 1], server.port).into();
    socket.connect(&addr.into()).unwrap();
    let mut client = WireClient::new(socket.into());

    let mut request = Vec::with_capacity(BLOCKING_REPLY_BYTES + 16);
    request.extend_from_slice(b"SET big ");
    request.resize(request.len() + BLOCKING_REPLY_BYTES, b'x');
    request.push(b'\n');
    client.send(&request);
    drop(request);
    assert_eq!(client.read_line().as_deref(), Some("OK"));

    client.send(b"GET big\n");
    let mut first = [0u8; 1];
    client.reader.read_exact(&mut first).unwrap();
    assert_eq!(first[0], b'x');
    client
}

/// Poll until the server no longer accepts connections, which shows it has
/// begun to shut down.
fn wait_until_not_listening(server: &mut ServerProcess) {
    let start = Instant::now();
    while still_serving(server.port, &server.db_path) {
        assert!(start.elapsed() < DEADLINE, "the server kept accepting connections after the signal");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// With a connection that cannot finish and a grace period far longer than
/// the test, the first signal leaves the process waiting; the second one
/// ends it at once with a failure status.
///
/// The wait in the middle also shows that `DISKDB_SHUTDOWN_TIMEOUT` is read:
/// with the default of 5 seconds the process would be gone by then. That
/// check is one-sided, so a slow machine cannot make it fail.
#[test]
fn second_signal_during_shutdown_exits_immediately_with_failure() {
    let dir = TempDir::new().unwrap();
    let big_line = BIG_LINE_LIMIT.to_string();
    let mut server = ServerProcess::start(
        &dir.path().join("db"),
        &[("DISKDB_SHUTDOWN_TIMEOUT", "3600"), ("DISKDB_MAX_LINE_BYTES", &big_line)],
    );
    let _stuck = block_process_on_write(&server);

    server.signal("TERM");
    wait_until_not_listening(&mut server);
    std::thread::sleep(Duration::from_secs(8));
    assert!(
        server.child.try_wait().unwrap().is_none(),
        "the server exited although a connection was still open and the grace period is an hour"
    );

    server.signal("INT");
    let status = server.wait_for_exit();
    assert_eq!(status.code(), Some(1), "expected exit code 1, got {}", status);
    let stderr = server.stderr();
    assert!(stderr.contains("during shutdown"), "unexpected stderr: {:?}", stderr);
}

/// The grace period applies to the binary too: a connection that cannot
/// finish is aborted and the process still exits with code 0.
#[test]
fn sigterm_with_a_stuck_connection_exits_zero_after_the_grace_period() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("db");
    let big_line = BIG_LINE_LIMIT.to_string();
    let mut server = ServerProcess::start(
        &db_path,
        &[("DISKDB_SHUTDOWN_TIMEOUT", "1"), ("DISKDB_MAX_LINE_BYTES", &big_line)],
    );
    let mut writer = server.connect();
    assert_eq!(writer.command("SET small value"), "OK");
    let _stuck = block_process_on_write(&server);

    server.signal("TERM");
    let status = server.wait_for_exit();
    assert_eq!(status.code(), Some(0), "expected exit code 0, got {}; stderr: {}", status, server.stderr());

    let server = ServerProcess::start(&db_path, &[]);
    let mut client = server.connect();
    assert_eq!(client.command("GET small"), "value");
    assert_eq!(client.command("EXISTS big"), "1");
}

/// Write through `connections` connections until the server goes away.
/// Returns the number of `INCR storm:ctr` commands that were answered.
fn storm_writers(port: u16, connections: usize) -> Vec<std::thread::JoinHandle<u64>> {
    (0..connections)
        .map(|writer| {
            std::thread::spawn(move || {
                let mut acknowledged = 0u64;
                let Ok(stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else { return 0 };
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(DEADLINE));
                let mut reader = StdBufReader::new(stream);
                let mut line = String::new();
                loop {
                    for command in ["INCR storm:ctr\n".to_string(), format!("RPUSH storm:list:{} {}\n", writer, "x".repeat(50))] {
                        if reader.get_mut().write_all(command.as_bytes()).is_err() {
                            return acknowledged;
                        }
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(n) if n > 0 => {}
                            _ => return acknowledged,
                        }
                        if command.starts_with("INCR") && line.trim_end().parse::<u64>().is_ok() {
                            acknowledged += 1;
                        }
                    }
                }
            })
        })
        .collect()
}

/// A second signal at any moment of a shutdown under load: the process
/// exits with status 0 (the shutdown had finished) or 1 (it was cut short),
/// never by a crash, and in both cases the database is intact and holds
/// every acknowledged write.
///
/// It used to die of a memory fault in about half the runs: the second
/// signal called `std::process::exit` on a runtime thread, whose exit
/// handlers destroyed RocksDB's global objects while the main thread was
/// closing the database.
#[test]
fn second_signal_under_load_exits_with_status_zero_or_one_and_keeps_the_data() {
    const ROUNDS_PER_GAP: usize = 10;
    const WRITERS: usize = 16;
    let mut outcomes = std::collections::BTreeMap::new();
    for gap_ms in [0u64, 1, 5, 20, 100] {
        for round in 0..ROUNDS_PER_GAP {
            let dir = TempDir::new().unwrap();
            let db_path = dir.path().join("db");
            let mut server = ServerProcess::start(&db_path, &[]);
            let writers = storm_writers(server.port, WRITERS);
            std::thread::sleep(Duration::from_millis(250));

            server.signal("TERM");
            std::thread::sleep(Duration::from_millis(gap_ms));
            // The process may be gone already: then `kill` fails, which is fine.
            let _ = Command::new("kill")
                .arg("-TERM")
                .arg(server.child.id().to_string())
                .stderr(Stdio::null())
                .status();
            let status = server.wait_for_exit();
            let what = format!("gap {} ms, round {}", gap_ms, round);
            assert!(
                matches!(status.code(), Some(0 | 1)),
                "{}: the server did not exit with status 0 or 1 but with {}; stderr: {}",
                what,
                status,
                server.stderr()
            );
            *outcomes.entry((gap_ms, status.code().unwrap())).or_insert(0usize) += 1;
            let acknowledged: u64 = writers.into_iter().map(|writer| writer.join().unwrap()).sum();

            let check = Command::new(env!("CARGO_BIN_EXE_diskdb"))
                .args(["check", "--path"])
                .arg(&db_path)
                .output()
                .unwrap();
            assert!(
                check.status.success(),
                "{}: `diskdb check` found problems: {}{}",
                what,
                String::from_utf8_lossy(&check.stdout),
                String::from_utf8_lossy(&check.stderr)
            );
            let server = ServerProcess::start(&db_path, &[]);
            let stored: u64 = server.connect().command("GET storm:ctr").parse().unwrap_or(0);
            assert!(
                stored >= acknowledged,
                "{}: {} INCRs were acknowledged but the counter is {}",
                what,
                acknowledged,
                stored
            );
        }
    }
    println!("exit statuses by (gap ms, status): {:?}", outcomes);
}

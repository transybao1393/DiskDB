//! Tests for password authentication (`AUTH`) and protected mode, on both
//! server kinds and over TCP, TLS and the Unix socket.
//!
//! Nothing here depends on how fast the machine is: `DEADLINE` is reached
//! only when something is broken.
#![cfg(unix)]

use diskdb::data_types::DataType;
use diskdb::protocol::Request;
use diskdb::storage::rocksdb_storage::RocksDBStorage;
use diskdb::storage::Storage;
use diskdb::{Config, Database, OptimizedServer, Password, Result, Server};
use std::io::{BufRead, BufReader as StdBufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

mod common;

/// Upper bound for anything that should happen promptly.
const DEADLINE: Duration = Duration::from_secs(60);

/// Grace period for tests in which every connection must close by itself.
const NO_ABORT_SECS: u64 = 3600;

const PASSWORD: &str = "correct-horse-battery-staple";

const NOAUTH: &str = "ERROR: NOAUTH Authentication required.";
const WRONGPASS: &str = "ERROR: WRONGPASS invalid username-password pair or user is disabled.";
const NO_PASSWORD: &str =
    "ERROR: ERR AUTH called without any password configured. Are you sure your configuration is correct?";

#[derive(Clone, Copy, Debug)]
enum Kind {
    Basic,
    Optimized,
}

const KINDS: [Kind; 2] = [Kind::Basic, Kind::Optimized];

#[derive(Clone, Copy, Debug)]
enum Transport {
    Tcp,
    Tls,
    Unix,
}

const TRANSPORTS: [Transport; 3] = [Transport::Tcp, Transport::Tls, Transport::Unix];

/// Every server kind over every transport.
fn all_setups() -> Vec<(Kind, Transport)> {
    KINDS.iter().flat_map(|kind| TRANSPORTS.iter().map(move |transport| (*kind, *transport))).collect()
}

/// A directory with a short path. Socket paths are limited to about 100
/// bytes, and the default temporary directory on macOS is already long.
fn short_dir() -> TempDir {
    tempfile::Builder::new().prefix("dk").tempdir_in("/tmp").unwrap()
}

/// Create a self-signed certificate and PKCS#8 key for `localhost` in `dir`.
fn generate_cert(dir: &Path) -> (PathBuf, PathBuf) {
    let cert = dir.join("cert.pem");
    let raw_key = dir.join("key.raw.pem");
    let key = dir.join("key.pem");

    let run = |args: &[&str]| {
        let output = Command::new("openssl")
            .args(args)
            .output()
            .expect("the TLS tests need the `openssl` command-line tool on PATH");
        assert!(
            output.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    };

    run(&[
        "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "30",
        "-subj", "/CN=localhost",
        "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1",
        "-addext", "extendedKeyUsage=serverAuth",
        "-keyout", raw_key.to_str().unwrap(),
        "-out", cert.to_str().unwrap(),
    ]);
    // The server loads PEM keys as PKCS#8; convert in case this openssl wrote PKCS#1.
    run(&[
        "pkcs8", "-topk8", "-nocrypt",
        "-in", raw_key.to_str().unwrap(),
        "-out", key.to_str().unwrap(),
    ]);
    (cert, key)
}

/// A server running in this process, reachable over one transport.
struct Running {
    dir: TempDir,
    transport: Transport,
    port: Option<u16>,
    socket: Option<PathBuf>,
    cert: Option<PathBuf>,
    /// The storage the server uses, to check what was really written.
    storage: Arc<RocksDBStorage>,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<Result<()>>,
}

impl Running {
    async fn connect(&self) -> Client {
        match self.transport {
            Transport::Tcp => {
                Client::new(TcpStream::connect(("127.0.0.1", self.port.unwrap())).await.unwrap())
            }
            Transport::Tls => {
                let pem = std::fs::read(self.cert.as_ref().unwrap()).unwrap();
                let connector = native_tls::TlsConnector::builder()
                    .disable_built_in_roots(true)
                    .add_root_certificate(native_tls::Certificate::from_pem(&pem).unwrap())
                    .build()
                    .unwrap();
                let tcp = TcpStream::connect(("127.0.0.1", self.port.unwrap())).await.unwrap();
                let tls = timeout(DEADLINE, tokio_native_tls::TlsConnector::from(connector).connect("localhost", tcp))
                    .await
                    .expect("the TLS handshake did not finish")
                    .expect("the TLS handshake failed");
                Client::new(tls)
            }
            Transport::Unix => Client::new(UnixStream::connect(self.socket.as_ref().unwrap()).await.unwrap()),
        }
    }

    async fn stored(&self, key: &str) -> Option<DataType> {
        self.storage.get(key).await.unwrap()
    }

    /// Where `BACKUP` writes when no backup path is configured.
    fn backup_dir(&self) -> PathBuf {
        self.dir.path().join("db-backups")
    }

    async fn shut_down(self) {
        self.shutdown.send(()).expect("the server stopped before it was told to");
        timeout(DEADLINE, self.task)
            .await
            .expect("the server did not stop after the signal")
            .expect("the server task panicked")
            .expect("shutdown failed");
    }
}

/// The configuration for one transport, on a port assigned by the operating
/// system. The Unix transport has no TCP listener at all.
fn config_for(dir: &Path, transport: Transport, password: Option<&str>) -> (Config, Option<PathBuf>) {
    let mut config = Config {
        server_port: 0,
        database_path: dir.join("db"),
        shutdown_timeout_secs: NO_ABORT_SECS,
        password: password.map(Password::new),
        ..Config::default()
    };
    let mut cert_path = None;
    match transport {
        Transport::Tcp => {}
        Transport::Tls => {
            let (cert, key) = generate_cert(dir);
            config.use_tls = true;
            config.cert_path = Some(cert.clone());
            config.key_path = Some(key);
            cert_path = Some(cert);
        }
        Transport::Unix => {
            config.tcp_enabled = false;
            config.unix_socket_path = Some(dir.join("s.sock"));
        }
    }
    (config, cert_path)
}

/// Bind a server and serve on it. The listeners are bound before this
/// returns.
async fn start_with(kind: Kind, transport: Transport, dir: TempDir, config: Config, cert: Option<PathBuf>) -> Running {
    let storage = Arc::new(RocksDBStorage::new(&config.database_path).unwrap());
    let socket = config.unix_socket_path.clone();
    let (shutdown, signal) = oneshot::channel::<()>();
    let signal = async move {
        let _ = signal.await;
    };
    let (port, task) = match kind {
        Kind::Basic => {
            let bound = Server::new(config, storage.clone()).unwrap().bind().await.unwrap();
            (bound.local_addr().map(|a| a.port()), tokio::spawn(bound.serve_with_shutdown(signal)))
        }
        Kind::Optimized => {
            let bound = OptimizedServer::new(config, storage.clone()).unwrap().bind().await.unwrap();
            (bound.local_addr().map(|a| a.port()), tokio::spawn(bound.serve_with_shutdown(signal)))
        }
    };
    Running { dir, transport, port, socket, cert, storage, shutdown, task }
}

async fn start(kind: Kind, transport: Transport, password: Option<&str>) -> Running {
    let dir = short_dir();
    let (config, cert) = config_for(dir.path(), transport, password);
    start_with(kind, transport, dir, config, cert).await
}

/// A line-protocol client over any stream.
struct Client {
    reader: BufReader<Box<dyn AsyncRead + Unpin + Send>>,
    writer: Box<dyn AsyncWrite + Unpin + Send>,
}

impl Client {
    fn new<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(stream: S) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self { reader: BufReader::new(Box::new(reader)), writer: Box::new(writer) }
    }

    async fn send(&mut self, data: &str) {
        timeout(DEADLINE, self.writer.write_all(data.as_bytes())).await.expect("write timed out").unwrap();
    }

    /// Read one reply line. `None` means the server closed the connection
    /// (a TLS connection closed without a close notification reads as an
    /// error, which counts as closed too).
    async fn read_line(&mut self) -> Option<String> {
        let mut line = String::new();
        match timeout(DEADLINE, self.reader.read_line(&mut line)).await.expect("no reply and no close") {
            Ok(n) if n > 0 => Some(line.trim_end().to_string()),
            _ => None,
        }
    }

    async fn command(&mut self, cmd: &str) -> String {
        self.send(&format!("{}\n", cmd)).await;
        self.read_line().await.unwrap_or_else(|| panic!("server closed the connection after a command"))
    }
}

fn string(value: &str) -> DataType {
    DataType::String(value.to_string())
}

// ---------------------------------------------------------------------------
// No password
// ---------------------------------------------------------------------------

#[tokio::test]
async fn without_a_password_commands_work_and_auth_reports_that_none_is_configured() {
    for (kind, transport) in all_setups() {
        let server = start(kind, transport, None).await;
        let mut client = server.connect().await;

        assert_eq!(client.command("SET k v").await, "OK", "{:?} {:?}", kind, transport);
        assert_eq!(client.command("AUTH anything").await, NO_PASSWORD, "{:?} {:?}", kind, transport);
        assert_eq!(client.command("AUTH default anything").await, NO_PASSWORD);
        // Not counted as failed attempts: the connection is never closed.
        for _ in 0..10 {
            assert_eq!(client.command("AUTH anything").await, NO_PASSWORD);
        }
        assert_eq!(client.command("GET k").await, "v", "{:?} {:?}", kind, transport);
        assert_eq!(client.command("PING").await, "PONG");

        drop(client);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// With a password
// ---------------------------------------------------------------------------

/// At least one command of every family, readers and writers, plus input
/// that does not parse.
const REFUSED_BEFORE_AUTH: &[&str] = &[
    "PING",
    "ECHO hello",
    "INFO",
    "SET fresh 1",
    "GET existing",
    "INCR counter",
    "DECR counter",
    "INCRBY counter 5",
    "DECRBY counter 5",
    "APPEND existing more",
    "LPUSH list a",
    "RPUSH list b",
    "LPOP list",
    "RPOP list",
    "LRANGE list 0 -1",
    "LLEN list",
    "SADD set a",
    "SREM set a",
    "SMEMBERS set",
    "SISMEMBER set a",
    "SCARD set",
    "HSET hash f v",
    "HGET hash f",
    "HDEL hash f",
    "HGETALL hash",
    "HEXISTS hash f",
    "ZADD zset 1 a",
    "ZREM zset a",
    "ZRANGE zset 0 -1",
    "ZSCORE zset a",
    "ZCARD zset",
    "JSON.SET doc $ 1",
    "JSON.GET doc $",
    "JSON.DEL doc $",
    "XADD stream * f v",
    "XRANGE stream - +",
    "XLEN stream",
    "TYPE existing",
    "EXISTS existing",
    "DEL existing",
    "FLUSHDB",
    "BACKUP",
    "BACKUP snapshot",
    "NOSUCHCOMMAND",
    "SET",
    "AUTH",
    "AUTH too many arguments",
];

const KEYS_NEVER_WRITTEN: &[&str] = &["fresh", "counter", "list", "set", "hash", "zset", "doc", "stream"];

#[tokio::test]
async fn with_a_password_nothing_is_executed_before_auth() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} {:?}", kind, transport);
        let server = start(kind, transport, Some(PASSWORD)).await;
        server.storage.set("existing", string("untouched")).await.unwrap();

        let mut client = server.connect().await;
        for command in REFUSED_BEFORE_AUTH {
            assert_eq!(client.command(command).await, NOAUTH, "{}: {}", context, command);
        }
        assert_eq!(server.stored("existing").await, Some(string("untouched")), "{}", context);
        for key in KEYS_NEVER_WRITTEN {
            assert_eq!(server.stored(key).await, None, "{}: {} was written before AUTH", context, key);
        }
        assert!(!server.backup_dir().exists(), "{}: BACKUP ran before AUTH", context);

        // Wrong credentials, in every form.
        assert_eq!(client.command("AUTH not-the-password").await, WRONGPASS, "{}", context);
        assert_eq!(client.command("AUTH default not-the-password").await, WRONGPASS, "{}", context);
        assert_eq!(client.command(&format!("AUTH admin {}", PASSWORD)).await, WRONGPASS, "{}", context);
        assert_eq!(client.command("GET existing").await, NOAUTH, "{}", context);

        // The right password.
        assert_eq!(client.command(&format!("AUTH {}", PASSWORD)).await, "OK", "{}", context);
        assert_eq!(client.command("PING").await, "PONG", "{}", context);
        assert_eq!(client.command("GET existing").await, "untouched", "{}", context);
        assert_eq!(client.command("SET fresh 1").await, "OK", "{}", context);
        assert_eq!(client.command("RPUSH list a b").await, "2", "{}", context);
        assert_eq!(client.command("HSET hash f v").await, "1", "{}", context);
        assert_eq!(client.command("INCR counter").await, "1", "{}", context);
        assert_eq!(server.stored("fresh").await, Some(string("1")), "{}", context);

        // Authentication belongs to the connection: a second one starts over.
        let mut second = server.connect().await;
        assert_eq!(second.command("GET fresh").await, NOAUTH, "{}", context);
        assert_eq!(second.command("SET fresh 2").await, NOAUTH, "{}", context);
        assert_eq!(server.stored("fresh").await, Some(string("1")), "{}", context);
        // The two-argument form, with the command in lower case.
        assert_eq!(second.command(&format!("auth default {}", PASSWORD)).await, "OK", "{}", context);
        assert_eq!(second.command("GET fresh").await, "1", "{}", context);
        // The first connection is unaffected by the second.
        assert_eq!(client.command("GET fresh").await, "1", "{}", context);

        // BACKUP works once authenticated.
        let backup = client.command("BACKUP snapshot").await;
        assert_eq!(Path::new(&backup), server.backup_dir().join("snapshot"), "{}", context);

        drop(client);
        drop(second);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_failed_auth_on_an_authenticated_connection_keeps_it_authenticated() {
    for kind in KINDS {
        let server = start(kind, Transport::Tcp, Some(PASSWORD)).await;
        let mut client = server.connect().await;
        assert_eq!(client.command(&format!("AUTH {}", PASSWORD)).await, "OK");
        assert_eq!(client.command("AUTH not-the-password").await, WRONGPASS);
        assert_eq!(client.command("SET k v").await, "OK", "{:?}", kind);
        drop(client);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// Pipelining
// ---------------------------------------------------------------------------

#[tokio::test]
async fn auth_inside_a_pipelined_batch_applies_to_the_requests_after_it_only() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} {:?}", kind, transport);
        let server = start(kind, transport, Some(PASSWORD)).await;
        let mut client = server.connect().await;

        // One write, so the optimized server sees one batch.
        client
            .send(&format!("SET before 1\nAUTH {}\nSET after 2\nGET after\n", PASSWORD))
            .await;
        assert_eq!(client.read_line().await.as_deref(), Some(NOAUTH), "{}", context);
        assert_eq!(client.read_line().await.as_deref(), Some("OK"), "{}", context);
        assert_eq!(client.read_line().await.as_deref(), Some("OK"), "{}", context);
        assert_eq!(client.read_line().await.as_deref(), Some("2"), "{}", context);

        assert_eq!(server.stored("before").await, None, "{}: a request ahead of AUTH was executed", context);
        assert_eq!(server.stored("after").await, Some(string("2")), "{}", context);

        drop(client);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_batch_that_exhausts_the_attempts_is_cut_off_there() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} {:?}", kind, transport);
        let server = start(kind, transport, Some(PASSWORD)).await;
        let mut client = server.connect().await;

        // Five failures, then a correct AUTH and a write that must never run.
        let mut batch = "AUTH not-the-password\n".repeat(5);
        batch.push_str(&format!("AUTH {}\nSET late 1\n", PASSWORD));
        client.send(&batch).await;
        for attempt in 1..=5 {
            assert_eq!(client.read_line().await.as_deref(), Some(WRONGPASS), "{}: attempt {}", context, attempt);
        }
        assert_eq!(client.read_line().await, None, "{}: the connection stayed open", context);
        assert_eq!(server.stored("late").await, None, "{}: a request behind the lockout was executed", context);

        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// Failed attempts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn five_failed_attempts_close_the_connection_and_only_that_connection() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} {:?}", kind, transport);
        let server = start(kind, transport, Some(PASSWORD)).await;

        let mut bystander = server.connect().await;
        assert_eq!(bystander.command(&format!("AUTH {}", PASSWORD)).await, "OK", "{}", context);

        let mut client = server.connect().await;
        for attempt in 1..=5 {
            // Refused commands in between neither count nor reset the count.
            assert_eq!(client.command("PING").await, NOAUTH, "{}: attempt {}", context, attempt);
            assert_eq!(
                client.command(&format!("AUTH wrong-{}", attempt)).await,
                WRONGPASS,
                "{}: attempt {}",
                context,
                attempt
            );
        }
        assert_eq!(client.read_line().await, None, "{}: the connection stayed open after 5 failures", context);

        // A sixth attempt cannot succeed: the server is no longer reading.
        // Depending on timing the write itself may fail; either way there is
        // never a reply.
        let _ = client.writer.write_all(format!("AUTH {}\nSET sixth 1\n", PASSWORD).as_bytes()).await;
        assert_eq!(client.read_line().await, None, "{}: a sixth attempt was answered", context);
        assert_eq!(server.stored("sixth").await, None, "{}", context);

        // Everyone else is served as before.
        assert_eq!(bystander.command("SET k v").await, "OK", "{}", context);
        let mut fresh = server.connect().await;
        assert_eq!(fresh.command(&format!("AUTH {}", PASSWORD)).await, "OK", "{}", context);
        assert_eq!(fresh.command("GET k").await, "v", "{}", context);

        drop((bystander, fresh));
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// Shutdown
// ---------------------------------------------------------------------------

#[tokio::test]
async fn graceful_shutdown_closes_unauthenticated_connections() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} {:?}", kind, transport);
        let server = start(kind, transport, Some(PASSWORD)).await;

        // One connection that never sent anything, one that was refused, one
        // that failed to authenticate and one that is authenticated.
        let mut silent = server.connect().await;
        let mut refused = server.connect().await;
        assert_eq!(refused.command("SET k v").await, NOAUTH, "{}", context);
        let mut failed = server.connect().await;
        assert_eq!(failed.command("AUTH not-the-password").await, WRONGPASS, "{}", context);
        let mut authenticated = server.connect().await;
        assert_eq!(authenticated.command(&format!("AUTH {}", PASSWORD)).await, "OK", "{}", context);
        assert_eq!(authenticated.command("SET kept 1").await, "OK", "{}", context);

        // The grace period is an hour, so this returns only if every
        // connection closed by itself.
        let storage = server.storage.clone();
        server.shut_down().await;

        for client in [&mut silent, &mut refused, &mut failed, &mut authenticated] {
            assert_eq!(client.read_line().await, None, "{}: a connection survived the shutdown", context);
        }
        assert_eq!(storage.get("kept").await.unwrap(), Some(string("1")), "{}", context);
        assert_eq!(storage.get("k").await.unwrap(), None, "{}", context);
    }
}

// ---------------------------------------------------------------------------
// Protected mode
// ---------------------------------------------------------------------------

async fn try_bind(kind: Kind, config: Config) -> std::result::Result<Option<u16>, String> {
    let storage = Arc::new(RocksDBStorage::new(&config.database_path).unwrap());
    // Dropping the bound server closes its listeners.
    match kind {
        Kind::Basic => match Server::new(config, storage).unwrap().bind().await {
            Ok(bound) => Ok(bound.local_addr().map(|a| a.port())),
            Err(e) => Err(e.to_string()),
        },
        Kind::Optimized => match OptimizedServer::new(config, storage).unwrap().bind().await {
            Ok(bound) => Ok(bound.local_addr().map(|a| a.port())),
            Err(e) => Err(e.to_string()),
        },
    }
}

fn assert_protected_mode_message(message: &str) {
    assert!(message.contains("Protected mode"), "{}", message);
    assert!(message.contains("0.0.0.0"), "{}", message);
    // The two ways out, and the override.
    assert!(message.contains("DISKDB_PASSWORD"), "{}", message);
    assert!(message.contains("DISKDB_PASSWORD_FILE"), "{}", message);
    assert!(message.contains("DISKDB_BIND=127.0.0.1"), "{}", message);
    assert!(message.contains("DISKDB_PROTECTED_MODE=off"), "{}", message);
}

#[tokio::test]
async fn protected_mode_refuses_a_non_loopback_bind_without_a_password() {
    for kind in KINDS {
        let dir = short_dir();
        let config = Config {
            server_port: 0,
            database_path: dir.path().join("db"),
            bind_address: "0.0.0.0".to_string(),
            ..Config::default()
        };
        assert!(config.protected_mode, "protected mode must be on by default");
        let message = try_bind(kind, config).await.expect_err("bound 0.0.0.0 without a password");
        assert_protected_mode_message(&message);
    }
}

#[tokio::test]
async fn a_non_loopback_bind_works_with_a_password_or_with_the_override() {
    for kind in KINDS {
        // With a password: binds, and clients must authenticate.
        let dir = short_dir();
        let (mut config, _) = config_for(dir.path(), Transport::Tcp, Some(PASSWORD));
        config.bind_address = "0.0.0.0".to_string();
        let server = start_with(kind, Transport::Tcp, dir, config, None).await;
        let mut client = server.connect().await;
        assert_eq!(client.command("PING").await, NOAUTH, "{:?}", kind);
        assert_eq!(client.command(&format!("AUTH {}", PASSWORD)).await, "OK", "{:?}", kind);
        drop(client);
        server.shut_down().await;

        // With the override: binds, and there is nothing to authenticate with.
        let dir = short_dir();
        let (mut config, _) = config_for(dir.path(), Transport::Tcp, None);
        config.bind_address = "0.0.0.0".to_string();
        config.protected_mode = false;
        let server = start_with(kind, Transport::Tcp, dir, config, None).await;
        let mut client = server.connect().await;
        assert_eq!(client.command("PING").await, "PONG", "{:?}", kind);
        drop(client);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn loopback_and_unix_socket_only_servers_need_no_password() {
    for kind in KINDS {
        // The default: loopback TCP.
        let dir = short_dir();
        let (config, _) = config_for(dir.path(), Transport::Tcp, None);
        assert_eq!(config.bind_address, "127.0.0.1");
        assert!(try_bind(kind, config).await.expect("loopback needs no password").is_some());

        // Unix socket only. The bind address is not used, whatever it says.
        let dir = short_dir();
        let (mut config, _) = config_for(dir.path(), Transport::Unix, None);
        config.bind_address = "0.0.0.0".to_string();
        assert_eq!(try_bind(kind, config).await.expect("a Unix socket needs no password"), None);

        // A Unix socket next to a non-loopback TCP listener does not excuse
        // the TCP listener.
        let dir = short_dir();
        let (mut config, _) = config_for(dir.path(), Transport::Unix, None);
        config.tcp_enabled = true;
        config.bind_address = "0.0.0.0".to_string();
        let socket = config.unix_socket_path.clone().unwrap();
        let message = try_bind(kind, config).await.expect_err("bound 0.0.0.0 without a password");
        assert_protected_mode_message(&message);
        assert!(!socket.exists(), "the socket was created although the server refused to start");
    }
}

#[test]
fn protected_mode_treats_only_loopback_addresses_as_local() {
    let check = |address: &str| Config { bind_address: address.to_string(), ..Config::default() }.validate_listeners();

    for local in ["127.0.0.1", "127.0.0.2", "127.255.255.254", "::1"] {
        assert!(check(local).is_ok(), "{} was treated as remote", local);
    }
    for remote in ["0.0.0.0", "::", "192.168.1.10", "10.0.0.1", "169.254.1.1", "2001:db8::1", "128.0.0.1"] {
        let message = check(remote).expect_err(remote).to_string();
        assert!(message.contains("Protected mode") && message.contains(remote), "{}", message);

        let with_password = Config {
            bind_address: remote.to_string(),
            password: Some(PASSWORD.into()),
            ..Config::default()
        };
        assert!(with_password.validate_listeners().is_ok(), "{} with a password", remote);
        let overridden = Config { bind_address: remote.to_string(), protected_mode: false, ..Config::default() };
        assert!(overridden.validate_listeners().is_ok(), "{} with the override", remote);
    }
}

#[test]
fn clear_text_password_on_a_remote_address_is_warned_about() {
    let remote = Config { bind_address: "0.0.0.0".to_string(), password: Some(PASSWORD.into()), ..Config::default() };
    let warnings = remote.listener_warnings();
    assert_eq!(warnings.len(), 1, "{:?}", warnings);
    assert!(warnings[0].contains("clear text") && warnings[0].contains("TLS"), "{}", warnings[0]);
    assert!(!warnings[0].contains(PASSWORD));

    // TLS on, loopback, or no TCP at all: nothing to warn about.
    assert!(Config { use_tls: true, ..remote.clone() }.listener_warnings().is_empty());
    assert!(Config { bind_address: "127.0.0.1".to_string(), ..remote.clone() }.listener_warnings().is_empty());
    assert!(Config { tcp_enabled: false, ..remote.clone() }.listener_warnings().is_empty());
    assert!(Config::default().listener_warnings().is_empty());

    // Running open to the network on purpose is warned about as well.
    let open = Config { bind_address: "0.0.0.0".to_string(), protected_mode: false, ..Config::default() };
    assert_eq!(open.listener_warnings().len(), 1);
}

// ---------------------------------------------------------------------------
// The password never shows
// ---------------------------------------------------------------------------

#[test]
fn password_is_absent_from_debug_output_and_request_text() {
    let config = Config { password: Some(PASSWORD.into()), ..Config::default() };
    let debug = format!("{:?} {:#?}", config, config);
    assert!(!debug.contains(PASSWORD), "{}", debug);
    assert!(debug.contains("password"), "the field itself should still be listed: {}", debug);

    for line in [format!("AUTH {}", PASSWORD), format!("AUTH default {}", PASSWORD)] {
        let request = Request::parse(&line).unwrap();
        match &request {
            Request::Auth { password, .. } => assert_eq!(password.expose(), PASSWORD),
            other => panic!("{:?} parsed as {:?}", line.replace(PASSWORD, "..."), other),
        }
        assert!(!format!("{:?} {:#?}", request, request).contains(PASSWORD));
        assert!(!request.to_string().contains(PASSWORD));
        assert!(request.to_string().starts_with("AUTH "));
    }

    // Parse errors do not repeat the arguments.
    for line in ["AUTH".to_string(), format!("AUTH default {} extra", PASSWORD)] {
        let error = Request::parse(&line).expect_err("accepted a malformed AUTH");
        assert!(!format!("{} {:?}", error, error).contains(PASSWORD));
    }
}

#[test]
fn unusable_passwords_are_rejected_without_being_repeated() {
    for bad in ["two words", "tab\tseparated", "line\nbreak", "bell\u{7}", ""] {
        let config = Config { password: Some(bad.into()), ..Config::default() };
        let error = config.validate_listeners().expect_err("accepted an unusable password");
        let text = format!("{} {:?}", error, error);
        assert!(text.contains("password"), "{}", text);
        if !bad.is_empty() {
            assert!(!text.contains(bad), "the error repeats the password: {}", text);
        }
    }
}

#[tokio::test]
async fn a_server_refuses_to_bind_with_an_unusable_password() {
    for kind in KINDS {
        let dir = short_dir();
        let (config, _) = config_for(dir.path(), Transport::Tcp, Some("two words"));
        let message = try_bind(kind, config).await.expect_err("bound with a password no client can send");
        assert!(message.contains("whitespace"), "{}", message);
        assert!(!message.contains("two words"), "{}", message);
    }
}

// ---------------------------------------------------------------------------
// Embedded use
// ---------------------------------------------------------------------------

#[tokio::test]
async fn embedded_use_has_no_authentication() {
    let dir = TempDir::new().unwrap();
    let db = Database::open(dir.path().join("db")).unwrap();

    // No AUTH needed, and AUTH itself is an error, not a data command.
    db.set("k", "v").await.unwrap();
    for line in ["AUTH something", "AUTH default something"] {
        let error = db.execute_str(line).await.expect_err("AUTH succeeded on an embedded database").to_string();
        assert!(error.contains("network connections"), "{}", error);
        assert!(!error.contains("something"), "{}", error);
    }
    assert_eq!(db.get("k").await.unwrap().as_deref(), Some("v"));
    assert_eq!(db.get("something").await.unwrap(), None);
    assert_eq!(db.get("default").await.unwrap(), None);

    // A server created from the database enforces its own password, while
    // the embedded handle stays unrestricted.
    let config = Config { server_port: 0, password: Some(PASSWORD.into()), ..Config::default() };
    let bound = db.server(config).unwrap().bind().await.unwrap();
    let port = bound.local_addr().unwrap().port();
    let task = tokio::spawn(bound.serve());
    let mut client = Client::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
    assert_eq!(client.command("GET k").await, NOAUTH);
    assert_eq!(client.command(&format!("AUTH {}", PASSWORD)).await, "OK");
    assert_eq!(client.command("GET k").await, "v");
    assert_eq!(db.get("k").await.unwrap().as_deref(), Some("v"));
    task.abort();
}

// ---------------------------------------------------------------------------
// The real binary
// ---------------------------------------------------------------------------

/// Kills the process if the test ends before it exits.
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
        .env_remove("DISKDB_PASSWORD")
        .env_remove("DISKDB_PASSWORD_FILE")
        .env_remove("DISKDB_PROTECTED_MODE")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    command
}

/// Start the binary and wait until it reports its TCP port.
fn start_binary(db_path: &Path, env: &[(&str, &str)]) -> (KillOnDrop, u16) {
    let mut server = KillOnDrop(server_command(db_path, env).spawn().unwrap());
    let port = common::wait_for_tcp_port(&mut server.0, DEADLINE);
    (server, port)
}

/// Run the binary with a configuration it must refuse. Returns its exit
/// code and stderr.
fn refused_binary(db_path: &Path, env: &[(&str, &str)]) -> (Option<i32>, String) {
    let mut server = KillOnDrop(server_command(db_path, env).spawn().unwrap());
    let (code, stderr) = server.wait_for_exit();
    assert_ne!(code, Some(0), "the server exited successfully; stderr: {}", stderr);
    assert!(code.is_some(), "the server was killed by a signal; stderr: {}", stderr);
    (code, stderr)
}

/// A blocking line-protocol client.
struct WireClient {
    reader: StdBufReader<std::net::TcpStream>,
}

impl WireClient {
    fn connect(port: u16) -> Self {
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        stream.set_write_timeout(Some(DEADLINE)).unwrap();
        Self { reader: StdBufReader::new(stream) }
    }

    fn command(&mut self, cmd: &str) -> String {
        self.reader.get_mut().write_all(format!("{}\n", cmd).as_bytes()).unwrap();
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).unwrap();
        assert!(n > 0, "server closed the connection after a command");
        line.trim_end().to_string()
    }
}

#[test]
fn binary_takes_the_password_from_the_environment_and_never_logs_it() {
    let dir = TempDir::new().unwrap();
    let (mut server, port) = start_binary(
        &dir.path().join("db"),
        &[("DISKDB_PASSWORD", PASSWORD), ("RUST_LOG", "trace")],
    );

    let mut client = WireClient::connect(port);
    assert_eq!(client.command("SET k v"), NOAUTH);
    assert_eq!(client.command("AUTH a-wrong-guess-1234"), WRONGPASS);
    assert_eq!(client.command(&format!("AUTH {}", PASSWORD)), "OK");
    assert_eq!(client.command("SET k v"), "OK");
    assert_eq!(client.command(&format!("AUTH default {}", PASSWORD)), "OK");
    drop(client);

    server.signal("TERM");
    let (code, stderr) = server.wait_for_exit();
    assert_eq!(code, Some(0), "stderr: {}", stderr);
    // The log was really captured at trace level.
    assert!(stderr.contains("New connection from"), "stderr: {}", stderr);
    assert!(!stderr.contains(PASSWORD), "the password was logged: {}", stderr);
    assert!(!stderr.contains("a-wrong-guess-1234"), "a password attempt was logged: {}", stderr);
}

#[test]
fn binary_reads_the_password_from_a_file() {
    for (contents, password) in [
        (format!("{}\n", PASSWORD), PASSWORD),
        (format!("{}\r\n", PASSWORD), PASSWORD),
        (PASSWORD.to_string(), PASSWORD),
    ] {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("password");
        std::fs::write(&file, contents).unwrap();
        let (_server, port) =
            start_binary(&dir.path().join("db"), &[("DISKDB_PASSWORD_FILE", file.to_str().unwrap())]);

        let mut client = WireClient::connect(port);
        assert_eq!(client.command("PING"), NOAUTH);
        assert_eq!(client.command("AUTH not-the-password"), WRONGPASS);
        assert_eq!(client.command(&format!("AUTH {}", password)), "OK");
        assert_eq!(client.command("PING"), "PONG");
    }
}

#[test]
fn binary_treats_an_empty_password_variable_as_unset() {
    let dir = TempDir::new().unwrap();
    let (_server, port) =
        start_binary(&dir.path().join("db"), &[("DISKDB_PASSWORD", ""), ("DISKDB_PASSWORD_FILE", "")]);
    let mut client = WireClient::connect(port);
    assert_eq!(client.command("PING"), "PONG");
    assert_eq!(client.command("AUTH anything"), NO_PASSWORD);
}

#[test]
fn binary_rejects_unusable_password_settings_without_repeating_the_password() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("db");
    let file = dir.path().join("password");
    std::fs::write(&file, "secret-from-the-file\n").unwrap();
    let file = file.to_str().unwrap();

    // Both sources at once.
    let (_, stderr) = refused_binary(&db, &[("DISKDB_PASSWORD", PASSWORD), ("DISKDB_PASSWORD_FILE", file)]);
    assert!(stderr.contains("DISKDB_PASSWORD") && stderr.contains("DISKDB_PASSWORD_FILE"), "{}", stderr);
    assert!(!stderr.contains(PASSWORD) && !stderr.contains("secret-from-the-file"), "{}", stderr);

    // Whitespace and control characters, from either source.
    for bad in ["two words", "tab\tseparated", "trailing-space "] {
        let (_, stderr) = refused_binary(&db, &[("DISKDB_PASSWORD", bad)]);
        assert!(stderr.contains("whitespace"), "{}", stderr);
        assert!(!stderr.contains(bad), "the error repeats the password: {}", stderr);
    }
    let multi_line = dir.path().join("multi-line");
    std::fs::write(&multi_line, "first-line-secret\nsecond-line-secret\n").unwrap();
    let (_, stderr) = refused_binary(&db, &[("DISKDB_PASSWORD_FILE", multi_line.to_str().unwrap())]);
    assert!(stderr.contains("whitespace"), "{}", stderr);
    assert!(!stderr.contains("first-line-secret") && !stderr.contains("second-line-secret"), "{}", stderr);

    // A file that is missing or empty is an error, not "no password".
    let missing = dir.path().join("missing");
    let (_, stderr) = refused_binary(&db, &[("DISKDB_PASSWORD_FILE", missing.to_str().unwrap())]);
    assert!(stderr.contains("DISKDB_PASSWORD_FILE") && stderr.contains("missing"), "{}", stderr);
    let empty = dir.path().join("empty");
    std::fs::write(&empty, "\n").unwrap();
    let (_, stderr) = refused_binary(&db, &[("DISKDB_PASSWORD_FILE", empty.to_str().unwrap())]);
    assert!(stderr.contains("is empty"), "{}", stderr);

    // Nothing was opened or created along the way.
    assert!(!db.exists(), "the database was created although the configuration was refused");
}

#[test]
fn binary_refuses_a_non_loopback_bind_without_a_password() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("db");

    let (_, stderr) = refused_binary(&db, &[("DISKDB_BIND", "0.0.0.0")]);
    assert_protected_mode_message(&stderr);
    assert!(!db.exists(), "the database was created although the server refused to start");

    let (_, stderr) = refused_binary(&db, &[("DISKDB_BIND", "0.0.0.0"), ("DISKDB_PROTECTED_MODE", "sometimes")]);
    assert!(stderr.contains("DISKDB_PROTECTED_MODE") && stderr.contains("sometimes"), "{}", stderr);
}

#[test]
fn binary_binds_a_non_loopback_address_with_a_password_or_the_override() {
    let dir = TempDir::new().unwrap();
    let (mut server, port) = start_binary(
        &dir.path().join("db"),
        &[("DISKDB_BIND", "0.0.0.0"), ("DISKDB_PASSWORD", PASSWORD), ("RUST_LOG", "warn")],
    );
    let mut client = WireClient::connect(port);
    assert_eq!(client.command("PING"), NOAUTH);
    assert_eq!(client.command(&format!("AUTH {}", PASSWORD)), "OK");
    drop(client);
    server.signal("TERM");
    let (code, stderr) = server.wait_for_exit();
    assert_eq!(code, Some(0), "stderr: {}", stderr);
    // The password crosses the network unencrypted: say so, without it.
    assert!(stderr.contains("clear text"), "stderr: {}", stderr);
    assert!(!stderr.contains(PASSWORD), "stderr: {}", stderr);

    let dir = TempDir::new().unwrap();
    let (_server, port) = start_binary(
        &dir.path().join("db"),
        &[("DISKDB_BIND", "0.0.0.0"), ("DISKDB_PROTECTED_MODE", "off")],
    );
    let mut client = WireClient::connect(port);
    assert_eq!(client.command("PING"), "PONG");
}

#[test]
fn binary_on_loopback_needs_no_password() {
    let dir = TempDir::new().unwrap();
    let (_server, port) = start_binary(&dir.path().join("db"), &[]);
    let mut client = WireClient::connect(port);
    assert_eq!(client.command("PING"), "PONG");
}

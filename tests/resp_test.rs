//! Tests for the Redis wire protocol (RESP2), on both server kinds and over
//! TCP, TLS and the Unix socket.
//!
//! Nothing here depends on how fast the machine is: `DEADLINE` is reached
//! only when something is broken.
#![cfg(unix)]

use diskdb::clock::ManualClock;
use diskdb::commands::CommandExecutor;
use diskdb::data_types::{DataType, StreamEntry};
use diskdb::protocol::{Request, Response};
use diskdb::storage::format::FormatMarker;
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::Storage;
use diskdb::{Config, OptimizedClient, OptimizedServer, Password, Result, Server};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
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

const PASSWORD: &str = "correct-horse-battery-staple";

const NOAUTH: &str = "NOAUTH Authentication required.";
const WRONGPASS: &str = "WRONGPASS invalid username-password pair or user is disabled.";
const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";
const NOPROTO: &str = "NOPROTO unsupported protocol version: only RESP2 (HELLO 2) is supported";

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
    _dir: TempDir,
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
                let stream = TcpStream::connect(("127.0.0.1", self.port.unwrap())).await.unwrap();
                stream.set_nodelay(true).unwrap();
                Client::new(stream)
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

    async fn shut_down(self) {
        self.shutdown.send(()).expect("the server stopped before it was told to");
        timeout(DEADLINE, self.task)
            .await
            .expect("the server did not stop after the signal")
            .expect("the server task panicked")
            .expect("shutdown failed");
    }
}

/// Bind a server and serve on it. The listeners are bound before this
/// returns.
async fn start_with(
    kind: Kind,
    transport: Transport,
    password: Option<&str>,
    configure: impl FnOnce(&mut Config),
) -> Running {
    let dir = short_dir();
    let mut config = Config {
        server_port: 0,
        database_path: dir.path().join("db"),
        shutdown_timeout_secs: NO_ABORT_SECS,
        password: password.map(Password::new),
        ..Config::default()
    };
    let mut cert = None;
    match transport {
        Transport::Tcp => {}
        Transport::Tls => {
            let (cert_path, key) = generate_cert(dir.path());
            config.use_tls = true;
            config.cert_path = Some(cert_path.clone());
            config.key_path = Some(key);
            cert = Some(cert_path);
        }
        Transport::Unix => {
            config.tcp_enabled = false;
            config.unix_socket_path = Some(dir.path().join("s.sock"));
        }
    }
    configure(&mut config);

    let storage = Arc::new(RocksDBStorage::with_options(&config.database_path, &StorageOptions::from(&config)).unwrap());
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
    Running { _dir: dir, transport, port, socket, cert, storage, shutdown, task }
}

async fn start(kind: Kind) -> Running {
    start_with(kind, Transport::Tcp, None, |_| {}).await
}

/// A decoded RESP2 reply.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Simple(String),
    Error(String),
    Int(i64),
    Bulk(Vec<u8>),
    Nil,
    Array(Vec<Value>),
}

fn ok() -> Value {
    Value::Simple("OK".to_string())
}

fn bulk(text: &str) -> Value {
    Value::Bulk(text.as_bytes().to_vec())
}

fn error(text: &str) -> Value {
    Value::Error(text.to_string())
}

fn bulks(items: &[&str]) -> Value {
    Value::Array(items.iter().map(|item| bulk(item)).collect())
}

/// An `XRANGE` reply as a RESP client gets it: one `[id, [field, value,
/// ...]]` array per entry.
fn entries(entries: &[(&str, &[&str])]) -> Value {
    Value::Array(entries.iter().map(|(id, fields)| Value::Array(vec![bulk(id), bulks(fields)])).collect())
}

/// Encode a request as a RESP array of bulk strings.
fn resp_bytes(args: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

fn resp(args: &[&str]) -> Vec<u8> {
    resp_bytes(&args.iter().map(|arg| arg.as_bytes()).collect::<Vec<_>>())
}

type Reader = BufReader<Box<dyn AsyncRead + Unpin + Send>>;

/// A client that speaks both protocols over any stream.
struct Client {
    reader: Reader,
    writer: Box<dyn AsyncWrite + Unpin + Send>,
}

fn read_value<'a>(reader: &'a mut Reader) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + 'a>> {
    Box::pin(async move {
        let mut line = Vec::new();
        match reader.read_until(b'\n', &mut line).await {
            Ok(n) if n > 0 => {}
            _ => return None,
        }
        assert!(line.ends_with(b"\r\n"), "reply line without CRLF: {:?}", String::from_utf8_lossy(&line));
        let text = String::from_utf8(line[1..line.len() - 2].to_vec()).expect("reply header is not UTF-8");
        Some(match line[0] {
            b'+' => Value::Simple(text),
            b'-' => Value::Error(text),
            b':' => Value::Int(text.parse().expect("bad integer reply")),
            b'$' => {
                let len: i64 = text.parse().expect("bad bulk length");
                if len < 0 {
                    assert_eq!(len, -1);
                    Value::Nil
                } else {
                    let mut data = vec![0; len as usize + 2];
                    reader.read_exact(&mut data).await.expect("truncated bulk reply");
                    assert!(data.ends_with(b"\r\n"), "bulk reply without CRLF");
                    data.truncate(len as usize);
                    Value::Bulk(data)
                }
            }
            b'*' => {
                let count: usize = text.parse().expect("bad array length");
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    items.push(read_value(reader).await.expect("truncated array reply"));
                }
                Value::Array(items)
            }
            other => panic!("unexpected reply type {:?} in {:?}", other as char, String::from_utf8_lossy(&line)),
        })
    })
}

impl Client {
    fn new<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(stream: S) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self { reader: BufReader::new(Box::new(reader)), writer: Box::new(writer) }
    }

    async fn send(&mut self, data: &[u8]) {
        timeout(DEADLINE, async {
            self.writer.write_all(data).await.unwrap();
            self.writer.flush().await.unwrap();
        })
        .await
        .expect("write timed out");
    }

    /// Send without failing if the server has already closed the connection.
    async fn send_ignoring_errors(&mut self, data: &[u8]) {
        let _ = timeout(DEADLINE, async {
            let _ = self.writer.write_all(data).await;
            let _ = self.writer.flush().await;
        })
        .await;
    }

    /// Read one RESP reply. `None` means the server closed the connection.
    async fn read(&mut self) -> Option<Value> {
        timeout(DEADLINE, read_value(&mut self.reader)).await.expect("no reply and no close")
    }

    async fn reply(&mut self) -> Value {
        self.read().await.expect("server closed the connection instead of replying")
    }

    /// Send one RESP request and read its reply.
    async fn call(&mut self, args: &[&str]) -> Value {
        self.send(&resp(args)).await;
        self.reply().await
    }

    async fn call_bytes(&mut self, args: &[&[u8]]) -> Value {
        self.send(&resp_bytes(args)).await;
        self.reply().await
    }

    /// Send `request` and return exactly as many reply bytes as `expected`
    /// has, for comparison.
    async fn wire(&mut self, request: &[u8], expected: &str) -> String {
        self.send(request).await;
        let mut data = vec![0; expected.len()];
        timeout(DEADLINE, self.reader.read_exact(&mut data))
            .await
            .expect("timed out waiting for the reply bytes")
            .unwrap_or_else(|e| panic!("connection ended while expecting {:?}: {}", expected, e));
        String::from_utf8_lossy(&data).into_owned()
    }

    /// Read one line-protocol reply line.
    async fn read_line(&mut self) -> Option<String> {
        let mut line = String::new();
        match timeout(DEADLINE, self.reader.read_line(&mut line)).await.expect("no reply and no close") {
            Ok(n) if n > 0 => Some(line.trim_end_matches('\n').to_string()),
            _ => None,
        }
    }

    /// Send one line-protocol request and read one reply line.
    async fn line(&mut self, command: &str) -> String {
        self.send(format!("{}\n", command).as_bytes()).await;
        self.read_line().await.expect("server closed the connection instead of replying")
    }

    /// Wait for the server to close the connection and return whatever it
    /// sent before that. A reset or a TLS close without notification counts
    /// as closed.
    async fn rest(&mut self) -> Vec<u8> {
        let mut rest = Vec::new();
        let _ = timeout(DEADLINE, self.reader.read_to_end(&mut rest))
            .await
            .expect("the server did not close the connection");
        rest
    }

    async fn assert_closed(&mut self) {
        let rest = self.rest().await;
        assert!(rest.is_empty(), "unexpected data before the close: {:?}", String::from_utf8_lossy(&rest));
    }

    /// The connection still answers.
    async fn assert_usable(&mut self) {
        assert_eq!(self.call(&["PING"]).await, Value::Simple("PONG".to_string()));
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_command_family_round_trips_on_every_server_and_transport() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} over {:?}", kind, transport);
        let server = start_with(kind, transport, None, |_| {}).await;
        let mut c = server.connect().await;

        // Strings and counters.
        assert_eq!(c.call(&["SET", "s", "hello world"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["GET", "s"]).await, bulk("hello world"), "{}", context);
        assert_eq!(c.call(&["get", "missing"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["APPEND", "s", "  !"]).await, Value::Int(14), "{}", context);
        assert_eq!(c.call(&["GET", "s"]).await, bulk("hello world  !"), "{}", context);
        assert_eq!(c.call(&["INCR", "n"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["INCRBY", "n", "41"]).await, Value::Int(42), "{}", context);
        assert_eq!(c.call(&["DECR", "n"]).await, Value::Int(41), "{}", context);
        assert_eq!(c.call(&["DECRBY", "n", "-9"]).await, Value::Int(50), "{}", context);
        assert_eq!(c.call(&["GET", "n"]).await, bulk("50"), "{}", context);

        // Lists.
        assert_eq!(c.call(&["RPUSH", "l", "a", "b c", ""]).await, Value::Int(3), "{}", context);
        assert_eq!(c.call(&["LPUSH", "l", "z"]).await, Value::Int(4), "{}", context);
        assert_eq!(c.call(&["LLEN", "l"]).await, Value::Int(4), "{}", context);
        assert_eq!(c.call(&["LRANGE", "l", "0", "-1"]).await, bulks(&["z", "a", "b c", ""]), "{}", context);
        assert_eq!(c.call(&["LPOP", "l"]).await, bulk("z"), "{}", context);
        assert_eq!(c.call(&["RPOP", "l"]).await, bulk(""), "{}", context);
        assert_eq!(c.call(&["LRANGE", "missing", "0", "-1"]).await, Value::Array(vec![]), "{}", context);
        assert_eq!(c.call(&["LPOP", "missing"]).await, Value::Nil, "{}", context);

        // Sets.
        assert_eq!(c.call(&["SADD", "set", "one", "two words", "one"]).await, Value::Int(2), "{}", context);
        assert_eq!(c.call(&["SCARD", "set"]).await, Value::Int(2), "{}", context);
        assert_eq!(c.call(&["SISMEMBER", "set", "two words"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["SISMEMBER", "set", "two"]).await, Value::Int(0), "{}", context);
        match c.call(&["SMEMBERS", "set"]).await {
            Value::Array(mut members) => {
                members.sort_by_key(|member| format!("{:?}", member));
                let mut expected = vec![bulk("one"), bulk("two words")];
                expected.sort_by_key(|member| format!("{:?}", member));
                assert_eq!(members, expected, "{}", context);
            }
            other => panic!("{}: SMEMBERS replied {:?}", context, other),
        }
        assert_eq!(c.call(&["SREM", "set", "one", "nope"]).await, Value::Int(1), "{}", context);

        // Hashes.
        assert_eq!(c.call(&["HSET", "h", "field one", "value one"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["HSET", "h", "field one", "value two"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["HGET", "h", "field one"]).await, bulk("value two"), "{}", context);
        assert_eq!(c.call(&["HGET", "h", "field"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["HEXISTS", "h", "field one"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["HGETALL", "h"]).await, bulks(&["field one", "value two"]), "{}", context);
        assert_eq!(c.call(&["HDEL", "h", "field one", "x"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["HGETALL", "h"]).await, Value::Array(vec![]), "{}", context);

        // Sorted sets.
        assert_eq!(c.call(&["ZADD", "z", "2", "second member", "1.5", "first"]).await, Value::Int(2), "{}", context);
        assert_eq!(c.call(&["ZCARD", "z"]).await, Value::Int(2), "{}", context);
        assert_eq!(c.call(&["ZSCORE", "z", "first"]).await, bulk("1.5"), "{}", context);
        assert_eq!(c.call(&["ZSCORE", "z", "nope"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["ZRANGE", "z", "0", "-1"]).await, bulks(&["first", "second member"]), "{}", context);
        assert_eq!(
            c.call(&["ZRANGE", "z", "0", "-1", "withscores"]).await,
            bulks(&["first", "1.5", "second member", "2"]),
            "{}",
            context
        );
        assert_eq!(c.call(&["ZREM", "z", "first"]).await, Value::Int(1), "{}", context);

        // JSON: the document keeps its spaces only inside strings.
        assert_eq!(c.call(&["JSON.SET", "j", "$", "{\"name\": \"two  spaces\",\n \"n\": 1}"]).await, ok(), "{}", context);
        match c.call(&["JSON.GET", "j", "$"]).await {
            Value::Bulk(json) => {
                let json = String::from_utf8(json).unwrap();
                assert!(json.contains("\"two  spaces\""), "{}: {}", context, json);
            }
            other => panic!("{}: JSON.GET replied {:?}", context, other),
        }
        assert_eq!(c.call(&["JSON.GET", "missing", "$"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["JSON.DEL", "j", "$"]).await, Value::Int(1), "{}", context);

        // Streams.
        assert_eq!(c.call(&["XADD", "x", "1-1", "field", "a value"]).await, bulk("1-1"), "{}", context);
        assert_eq!(c.call(&["XLEN", "x"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["XRANGE", "x", "-", "+"]).await, entries(&[("1-1", &["field", "a value"])]), "{}", context);
        assert_eq!(
            c.call(&["XRANGE", "x", "-", "+", "COUNT", "1"]).await,
            entries(&[("1-1", &["field", "a value"])]),
            "{}",
            context
        );

        // Keys and utilities.
        assert_eq!(c.call(&["TYPE", "s"]).await, Value::Simple("string".to_string()), "{}", context);
        assert_eq!(c.call(&["TYPE", "l"]).await, Value::Simple("list".to_string()), "{}", context);
        assert_eq!(c.call(&["TYPE", "missing"]).await, Value::Simple("none".to_string()), "{}", context);
        assert_eq!(c.call(&["EXISTS", "s", "l", "missing"]).await, Value::Int(2), "{}", context);
        assert_eq!(c.call(&["DEL", "s", "missing"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["PING"]).await, Value::Simple("PONG".to_string()), "{}", context);
        assert_eq!(c.call(&["PING", "hello there"]).await, bulk("hello there"), "{}", context);
        assert_eq!(c.call(&["ECHO", "a\r\nb"]).await, bulk("a\r\nb"), "{}", context);
        match c.call(&["INFO"]).await {
            Value::Bulk(info) => assert!(String::from_utf8(info).unwrap().contains("engine:rocksdb"), "{}", context),
            other => panic!("{}: INFO replied {:?}", context, other),
        }
        match c.call(&["BACKUP", "resp-backup"]).await {
            Value::Bulk(path) => assert!(String::from_utf8(path).unwrap().ends_with("resp-backup"), "{}", context),
            other => panic!("{}: BACKUP replied {:?}", context, other),
        }
        assert!(matches!(c.call(&["FLUSHDB"]).await, Value::Error(_)), "{}", context);

        // What is stored is what was sent.
        assert_eq!(server.stored("n").await, Some(DataType::String("50".to_string())), "{}", context);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn arguments_are_stored_exactly_as_sent() {
    let values = [
        "",
        " ",
        "  leading and trailing  ",
        "two\nlines",
        "crlf\r\ninside\r\n",
        "tab\there",
        "\"quoted\" 'text'",
        "héllo wörld ✓ 日本語 🎉",
        "*3\r\n$3\r\nSET\r\n",
        "nul\0inside",
    ];
    for kind in KINDS {
        let server = start(kind).await;
        let mut c = server.connect().await;
        for (i, value) in values.iter().enumerate() {
            // As a value, and as a key, a list item, a hash field and a set member.
            let key = format!("key {}", i);
            assert_eq!(c.call(&["SET", &key, value]).await, ok(), "{:?} {:?}", kind, value);
            assert_eq!(c.call(&["GET", &key]).await, bulk(value), "{:?} {:?}", kind, value);
            assert_eq!(server.stored(&key).await, Some(DataType::String(value.to_string())), "{:?} {:?}", kind, value);

            let as_key = format!("k:{}", value);
            assert_eq!(c.call(&["SET", &as_key, "v"]).await, ok(), "{:?} key {:?}", kind, value);
            assert_eq!(c.call(&["GET", &as_key]).await, bulk("v"), "{:?} key {:?}", kind, value);
            assert_eq!(c.call(&["EXISTS", &as_key]).await, Value::Int(1), "{:?} key {:?}", kind, value);

            assert_eq!(c.call(&["RPUSH", "list", value]).await, Value::Int(i as i64 + 1), "{:?} {:?}", kind, value);
            assert_eq!(c.call(&["HSET", "hash", value, value]).await, Value::Int(1), "{:?} {:?}", kind, value);
            assert_eq!(c.call(&["HGET", "hash", value]).await, bulk(value), "{:?} {:?}", kind, value);
            assert_eq!(c.call(&["SADD", "set", value]).await, Value::Int(1), "{:?} {:?}", kind, value);
            assert_eq!(c.call(&["SISMEMBER", "set", value]).await, Value::Int(1), "{:?} {:?}", kind, value);
        }
        assert_eq!(c.call(&["LRANGE", "list", "0", "-1"]).await, bulks(&values), "{:?}", kind);
        // The empty string is a key like any other.
        assert_eq!(c.call(&["SET", "", "empty key"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["GET", ""]).await, bulk("empty key"), "{:?}", kind);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn command_names_are_case_insensitive() {
    for kind in KINDS {
        let server = start(kind).await;
        let mut c = server.connect().await;
        assert_eq!(c.call(&["set", "k", "v"]).await, ok());
        assert_eq!(c.call(&["GeT", "k"]).await, bulk("v"));
        assert_eq!(c.call(&["json.set", "j", "$", "1"]).await, ok());
        assert_eq!(c.call(&["pInG"]).await, Value::Simple("PONG".to_string()));
        // Only the name: arguments keep their case.
        assert_eq!(c.call(&["GET", "K"]).await, Value::Nil);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_value_larger_than_the_line_limit_round_trips() {
    // Twice the default 1 MiB line limit, with line breaks in it.
    let value = "0123456789abcde\n".repeat(2 * 1024 * 1024 / 16);
    for (kind, transport) in all_setups() {
        let server = start_with(kind, transport, None, |_| {}).await;
        let mut c = server.connect().await;
        assert_eq!(c.call(&["SET", "big", &value]).await, ok(), "{:?} over {:?}", kind, transport);
        assert_eq!(c.call(&["GET", "big"]).await, bulk(&value), "{:?} over {:?}", kind, transport);
        assert_eq!(c.call(&["APPEND", "big", "x"]).await, Value::Int(value.len() as i64 + 1));
        // The same value is too long for the line protocol.
        if matches!(transport, Transport::Tcp) {
            let mut line_client = server.connect().await;
            line_client.send_ignoring_errors(format!("SET big2 {}\n", value.replace('\n', "_")).as_bytes()).await;
            let rest = String::from_utf8_lossy(&line_client.rest().await).into_owned();
            assert!(rest.contains("line exceeds 1048576 bytes"), "{:?}: {:?}", kind, rest);
        }
        c.assert_usable().await;
        server.shut_down().await;
    }
}

#[tokio::test]
async fn invalid_utf8_is_an_error_and_the_connection_stays_usable() {
    for kind in KINDS {
        let server = start(kind).await;
        let mut c = server.connect().await;
        let invalid: &[u8] = &[b'a', 0xff, 0xfe, b'b'];
        assert_eq!(
            c.call_bytes(&[b"SET", b"k", invalid]).await,
            error("ERR argument 2 is not valid UTF-8: DiskDB stores text, not arbitrary bytes"),
            "{:?}",
            kind
        );
        assert_eq!(
            c.call_bytes(&[b"GET", invalid]).await,
            error("ERR argument 1 is not valid UTF-8: DiskDB stores text, not arbitrary bytes"),
            "{:?}",
            kind
        );
        assert!(matches!(c.call_bytes(&[invalid, b"k"]).await, Value::Error(_)), "{:?}", kind);
        // A truncated multi-byte sequence.
        assert!(matches!(c.call_bytes(&[b"SET", b"k", &"é".as_bytes()[..1]]).await, Value::Error(_)), "{:?}", kind);
        assert_eq!(c.call(&["GET", "k"]).await, Value::Nil, "{:?}", kind);
        c.assert_usable().await;
        server.shut_down().await;
    }
}

#[tokio::test]
async fn keys_starting_with_nul_are_refused() {
    for kind in KINDS {
        let server = start(kind).await;
        let mut c = server.connect().await;
        for request in [
            vec!["SET", "\0key", "v"],
            vec!["GET", "\0key"],
            vec!["GET", "\0"],
            vec!["RPUSH", "\0list", "v"],
            vec!["HSET", "\0hash", "f", "v"],
            vec!["DEL", "ok", "\0key"],
            vec!["EXISTS", "\0key"],
            vec!["TYPE", "\0key"],
            vec!["GET", "\0diskdb:format"],
        ] {
            match c.call(&request).await {
                Value::Error(message) => assert!(message.contains("reserved"), "{:?} {:?}: {}", kind, request, message),
                other => panic!("{:?}: {:?} replied {:?}", kind, request, other),
            }
        }
        // NUL elsewhere in a key is fine.
        assert_eq!(c.call(&["SET", "k\0ey", "v"]).await, ok());
        c.assert_usable().await;
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// Wire format
// ---------------------------------------------------------------------------

/// Send `request`, expect exactly `expected`, and check nothing follows it.
async fn assert_wire(c: &mut Client, request: &[&str], expected: &str, context: &str) {
    assert_eq!(c.wire(&resp(request), expected).await, expected, "{} {:?}", context, request);
    assert_eq!(c.wire(&resp(&["ECHO", "end"]), "$3\r\nend\r\n").await, "$3\r\nend\r\n", "{} after {:?}", context, request);
}

#[tokio::test]
async fn replies_have_the_exact_resp2_encoding() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} over {:?}", kind, transport);
        let server = start_with(kind, transport, None, |_| {}).await;
        let mut c = server.connect().await;

        // Simple strings.
        assert_wire(&mut c, &["SET", "s", "v a l"], "+OK\r\n", &context).await;
        assert_wire(&mut c, &["PING"], "+PONG\r\n", &context).await;
        assert_wire(&mut c, &["TYPE", "s"], "+string\r\n", &context).await;
        assert_wire(&mut c, &["TYPE", "nope"], "+none\r\n", &context).await;
        // Bulk strings, including ones that look like other reply types.
        assert_wire(&mut c, &["GET", "s"], "$5\r\nv a l\r\n", &context).await;
        assert_wire(&mut c, &["ECHO", ""], "$0\r\n\r\n", &context).await;
        assert_wire(&mut c, &["ECHO", "OK"], "$2\r\nOK\r\n", &context).await;
        assert_wire(&mut c, &["ECHO", "+OK\r\n-ERR x\r\n"], "$13\r\n+OK\r\n-ERR x\r\n\r\n", &context).await;
        assert_wire(&mut c, &["ECHO", "é✓"], "$5\r\né✓\r\n", &context).await;
        assert_wire(&mut c, &["PING", "PONG"], "$4\r\nPONG\r\n", &context).await;
        // Null bulk string.
        assert_wire(&mut c, &["GET", "nope"], "$-1\r\n", &context).await;
        assert_wire(&mut c, &["LPOP", "nope"], "$-1\r\n", &context).await;
        assert_wire(&mut c, &["HGET", "nope", "f"], "$-1\r\n", &context).await;
        assert_wire(&mut c, &["ZSCORE", "nope", "m"], "$-1\r\n", &context).await;
        assert_wire(&mut c, &["CLIENT", "GETNAME"], "$-1\r\n", &context).await;
        // Integers.
        assert_wire(&mut c, &["INCRBY", "n", "-7"], ":-7\r\n", &context).await;
        assert_wire(&mut c, &["RPUSH", "l", "a", "", "c d"], ":3\r\n", &context).await;
        assert_wire(&mut c, &["EXISTS", "nope"], ":0\r\n", &context).await;
        // Arrays.
        assert_wire(&mut c, &["LRANGE", "nope", "0", "-1"], "*0\r\n", &context).await;
        assert_wire(&mut c, &["SMEMBERS", "nope"], "*0\r\n", &context).await;
        assert_wire(&mut c, &["HGETALL", "nope"], "*0\r\n", &context).await;
        assert_wire(&mut c, &["COMMAND"], "*0\r\n", &context).await;
        assert_wire(&mut c, &["LRANGE", "l", "0", "-1"], "*3\r\n$1\r\na\r\n$0\r\n\r\n$3\r\nc d\r\n", &context).await;
        // A nested array: the module list inside the HELLO reply.
        let hello = format!(
            "*14\r\n$6\r\nserver\r\n$6\r\ndiskdb\r\n$7\r\nversion\r\n${}\r\n{}\r\n$5\r\nproto\r\n:2\r\n$2\r\nid\r\n:0\r\n\
             $4\r\nmode\r\n$10\r\nstandalone\r\n$4\r\nrole\r\n$6\r\nmaster\r\n$7\r\nmodules\r\n*0\r\n",
            env!("CARGO_PKG_VERSION").len(),
            env!("CARGO_PKG_VERSION")
        );
        assert_wire(&mut c, &["HELLO"], &hello, &context).await;
        // Errors: a message keeps its own code, anything else gets ERR.
        assert_wire(&mut c, &["GET", "l"], &format!("-{}\r\n", WRONGTYPE), &context).await;
        assert_wire(&mut c, &["LLEN", "s"], &format!("-{}\r\n", WRONGTYPE), &context).await;
        assert_wire(&mut c, &["NOSUCH", "a"], "-ERR unknown command 'NOSUCH'\r\n", &context).await;
        assert_wire(&mut c, &["GET"], "-ERR Protocol error: GET requires exactly one argument\r\n", &context).await;
        assert_wire(&mut c, &["HELLO", "3"], &format!("-{}\r\n", NOPROTO), &context).await;
        assert_wire(&mut c, &["SELECT", "1"], "-ERR DB index is out of range\r\n", &context).await;
        assert_wire(&mut c, &["FLUSHDB"], "-ERR FLUSHDB not implemented for safety\r\n", &context).await;
        assert_wire(
            &mut c,
            &["AUTH", "x"],
            "-ERR AUTH called without any password configured. Are you sure your configuration is correct?\r\n",
            &context,
        )
        .await;
        // An unknown command name with line breaks cannot break the framing.
        assert_wire(&mut c, &["BAD\r\nNAME"], "-ERR unknown command 'BAD  NAME'\r\n", &context).await;

        server.shut_down().await;
    }
}

#[tokio::test]
async fn line_and_resp_requests_mix_on_one_connection() {
    for kind in KINDS {
        let server = start(kind).await;
        let mut c = server.connect().await;

        assert_eq!(c.line("SET a from-line").await, "OK", "{:?}", kind);
        assert_eq!(c.call(&["GET", "a"]).await, bulk("from-line"), "{:?}", kind);
        assert_eq!(c.call(&["SET", "b", "from resp"]).await, ok(), "{:?}", kind);
        assert_eq!(c.line("GET b").await, "from resp", "{:?}", kind);
        assert_eq!(c.line("PING").await, "PONG", "{:?}", kind);
        assert_eq!(c.call(&["PING"]).await, Value::Simple("PONG".to_string()), "{:?}", kind);
        assert_eq!(c.line("GET missing").await, "(nil)", "{:?}", kind);
        assert_eq!(c.call(&["RPUSH", "l", "x", "y"]).await, Value::Int(2), "{:?}", kind);
        c.send(b"LRANGE l 0 -1\n").await;
        assert_eq!(c.read_line().await.unwrap(), "x", "{:?}", kind);
        assert_eq!(c.read_line().await.unwrap(), "y", "{:?}", kind);
        assert_eq!(c.line("NOSUCH").await.starts_with("ERROR:"), true, "{:?}", kind);
        assert_eq!(c.call(&["NOSUCH"]).await, error("ERR unknown command 'NOSUCH'"), "{:?}", kind);

        // All in one write: each reply is in the protocol of its request.
        let mut batch = b"SET c 1\r\n".to_vec();
        batch.extend_from_slice(&resp(&["INCR", "c"]));
        batch.extend_from_slice(b"\nINCR c\n*0\r\n");
        batch.extend_from_slice(&resp(&["GET", "c"]));
        batch.extend_from_slice(b"GET c\n");
        let expected = "OK\n:2\r\n3\n$1\r\n3\r\n3\n";
        assert_eq!(c.wire(&batch, expected).await, expected, "{:?}", kind);
        c.assert_usable().await;
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_pipelined_batch_of_resp_requests_is_answered_in_order() {
    const REQUESTS: usize = 1000;
    for (kind, transport) in all_setups() {
        let server = start_with(kind, transport, None, |_| {}).await;
        let mut c = server.connect().await;
        let mut batch = Vec::new();
        for i in 0..REQUESTS {
            batch.extend_from_slice(&resp(&["SET", &format!("key:{}", i), &format!("value\n{}", i)]));
            batch.extend_from_slice(&resp(&["GET", &format!("key:{}", i)]));
            batch.extend_from_slice(&resp(&["RPUSH", "list", &i.to_string()]));
        }
        // Write and read concurrently, so neither side waits on a full buffer.
        let Client { reader, writer } = &mut c;
        let write = async {
            writer.write_all(&batch).await.unwrap();
            writer.flush().await.unwrap();
        };
        let read = async {
            for i in 0..REQUESTS {
                assert_eq!(read_value(reader).await, Some(ok()), "{:?} {:?} SET {}", kind, transport, i);
                assert_eq!(read_value(reader).await, Some(bulk(&format!("value\n{}", i))), "{:?} {:?} GET {}", kind, transport, i);
                assert_eq!(read_value(reader).await, Some(Value::Int(i as i64 + 1)), "{:?} {:?} RPUSH {}", kind, transport, i);
            }
        };
        timeout(DEADLINE, async { tokio::join!(write, read) }).await.expect("the batch was not answered");
        c.assert_usable().await;
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_request_sent_one_byte_at_a_time_is_assembled() {
    for (kind, transport) in all_setups() {
        let server = start_with(kind, transport, None, |_| {}).await;
        let mut c = server.connect().await;
        let mut requests = resp(&["SET", "slow key", "slow\r\nvalue"]);
        requests.extend_from_slice(&resp(&["GET", "slow key"]));
        for byte in &requests {
            c.send(std::slice::from_ref(byte)).await;
            // Give the server a chance to see the byte on its own.
            tokio::task::yield_now().await;
        }
        assert_eq!(c.reply().await, ok(), "{:?} over {:?}", kind, transport);
        assert_eq!(c.reply().await, bulk("slow\r\nvalue"), "{:?} over {:?}", kind, transport);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// Malformed input and limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn malformed_frames_get_a_protocol_error_and_a_closed_connection() {
    let frames: [(&[u8], &str); 14] = [
        (b"*x\r\n", "invalid multibulk length"),
        (b"*\r\n", "invalid multibulk length"),
        (b"*-5\r\n", "invalid multibulk length"),
        (b"*1.5\r\n", "invalid multibulk length"),
        (b"*2\n$3\r\nGET\r\n", "length header is not terminated by CRLF"),
        (b"*1\r\n:1\r\n", "expected '$', got ':'"),
        (b"*1\r\n+PING\r\n", "expected '$', got '+'"),
        (b"*1\r\nPING\r\n", "expected '$', got 'P'"),
        (b"*2\r\n$3\r\nGET\r\n*1\r\n$1\r\nk\r\n", "nested arrays are not allowed in a request"),
        (b"*1\r\n$-1\r\n", "invalid bulk length"),
        (b"*1\r\n$four\r\nPING\r\n", "invalid bulk length"),
        (b"*1\r\n$4\r\nPINGXX", "bulk string is not terminated by CRLF"),
        (b"*1\r\n$4\r\nPING\n\n", "bulk string is not terminated by CRLF"),
        (b"*1111111111111111111111111111111111111111111111", "length header is too long"),
    ];
    for (kind, transport) in all_setups() {
        let server = start_with(kind, transport, None, |_| {}).await;
        let mut bystander = server.connect().await;
        assert_eq!(bystander.call(&["SET", "bystander", "1"]).await, ok());

        for (frame, message) in frames {
            let context = format!("{:?} over {:?}: {:?}", kind, transport, String::from_utf8_lossy(frame));
            let mut c = server.connect().await;
            // A good request first: it is answered, then the bad frame ends
            // the connection, and what follows the bad frame is not executed.
            let mut data = resp(&["SET", "before", "1"]);
            data.extend_from_slice(frame);
            c.send(&data).await;
            c.send_ignoring_errors(&resp(&["SET", "after", "1"])).await;
            assert_eq!(c.read().await, Some(ok()), "{}", context);
            assert_eq!(c.read().await, Some(error(&format!("ERR Protocol error: {}", message))), "{}", context);
            c.assert_closed().await;
            assert_eq!(server.stored("after").await, None, "{}", context);

            bystander.assert_usable().await;
        }
        assert_eq!(bystander.call(&["GET", "bystander"]).await, bulk("1"));
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_declared_length_is_not_trusted() {
    for kind in KINDS {
        let server = start(kind).await;
        let mut bystander = server.connect().await;

        // More than the request limit: refused from the header alone.
        for header in [
            &b"*2\r\n$3\r\nSET\r\n$1073741824\r\n"[..],
            b"*1\r\n$9223372036854775807\r\n",
            b"*1\r\n$67108864\r\n",
        ] {
            let mut c = server.connect().await;
            c.send(header).await;
            assert_eq!(c.reply().await, error("ERR Protocol error: request exceeds 67108864 bytes"), "{:?}", kind);
            c.assert_closed().await;
        }

        // Within the limit, but the bytes never come: the server waits
        // without having allocated them, and the client can simply leave.
        let mut waiting = Vec::new();
        for _ in 0..20 {
            let mut c = server.connect().await;
            c.send(b"*3\r\n$3\r\nSET\r\n$7\r\npromise\r\n$60000000\r\nonly this much").await;
            waiting.push(c);
        }
        bystander.assert_usable().await;
        drop(waiting);
        bystander.assert_usable().await;
        assert_eq!(server.stored("promise").await, None, "{:?}", kind);
        // The grace period is an hour, so this returns only if the
        // abandoned connections were closed.
        server.shut_down().await;
    }
}

#[tokio::test]
async fn the_request_size_limit_is_enforced_and_configurable() {
    for kind in KINDS {
        let server = start_with(kind, Transport::Tcp, None, |c| c.max_request_bytes = 4096).await;
        let mut c = server.connect().await;

        // "*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$N\r\n" is 27 bytes when N has
        // four digits, and the value takes N + 2 more.
        let fits = "x".repeat(4096 - 27 - 2);
        assert_eq!(resp(&["SET", "k", &fits]).len(), 4096);
        assert_eq!(c.call(&["SET", "k", &fits]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["GET", "k"]).await, bulk(&fits), "{:?}", kind);

        let too_big = format!("{}x", fits);
        c.send_ignoring_errors(&resp(&["SET", "k2", &too_big])).await;
        assert_eq!(c.reply().await, error("ERR Protocol error: request exceeds 4096 bytes"), "{:?}", kind);
        // Whatever of the value was sent is discarded with the connection.
        let _ = c.rest().await;
        assert_eq!(server.stored("k2").await, None, "{:?}", kind);

        // Many small arguments add up as well.
        let mut c = server.connect().await;
        let many: Vec<String> = (0..1000).map(|i| i.to_string()).collect();
        let mut request = vec!["RPUSH", "l"];
        request.extend(many.iter().map(String::as_str));
        c.send_ignoring_errors(&resp(&request)).await;
        assert_eq!(c.reply().await, error("ERR Protocol error: request exceeds 4096 bytes"), "{:?}", kind);
        let _ = c.rest().await;
        assert_eq!(server.stored("l").await, None, "{:?}", kind);

        // The line limit is separate and unchanged.
        let mut c = server.connect().await;
        assert_eq!(c.line(&format!("SET line {}", "y".repeat(10_000))).await, "OK", "{:?}", kind);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn the_argument_count_limit_is_enforced() {
    for kind in KINDS {
        let server = start(kind).await;
        let mut c = server.connect().await;
        c.send(b"*1048577\r\n").await;
        assert_eq!(c.reply().await, error("ERR Protocol error: request has more than 1048576 arguments"), "{:?}", kind);
        c.assert_closed().await;

        // A request with many arguments, under the limit, works.
        let mut c = server.connect().await;
        let items: Vec<String> = (0..20_000).map(|i| i.to_string()).collect();
        let mut request = vec!["RPUSH", "l"];
        request.extend(items.iter().map(String::as_str));
        let Client { reader, writer } = &mut c;
        let data = resp(&request);
        let write = async {
            writer.write_all(&data).await.unwrap();
            writer.flush().await.unwrap();
        };
        let (_, reply) = timeout(DEADLINE, async { tokio::join!(write, read_value(reader)) }).await.expect("no reply");
        assert_eq!(reply, Some(Value::Int(20_000)), "{:?}", kind);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn an_unauthenticated_connection_has_much_smaller_limits() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} over {:?}", kind, transport);
        let server = start_with(kind, transport, Some(PASSWORD), |_| {}).await;

        // More than 10 arguments.
        let mut c = server.connect().await;
        c.send(b"*11\r\n").await;
        assert_eq!(c.reply().await, error("ERR Protocol error: unauthenticated multibulk length"), "{}", context);
        c.assert_closed().await;

        // More than 16 KiB, refused from the header alone.
        let mut c = server.connect().await;
        c.send(b"*2\r\n$4\r\nAUTH\r\n$16384\r\n").await;
        assert_eq!(c.reply().await, error("ERR Protocol error: unauthenticated bulk length"), "{}", context);
        c.assert_closed().await;

        // Ten arguments within 16 KiB are read, and refused for lack of AUTH.
        let mut c = server.connect().await;
        let filler = "x".repeat(1000);
        let mut request = vec!["RPUSH", "l"];
        request.extend(std::iter::repeat(filler.as_str()).take(8));
        assert_eq!(c.call(&request).await, error(NOAUTH), "{}", context);
        assert_eq!(server.stored("l").await, None, "{}", context);

        // After AUTH the normal limits apply, on the same connection.
        assert_eq!(c.call(&["AUTH", PASSWORD]).await, ok(), "{}", context);
        let big = "v".repeat(100_000);
        assert_eq!(c.call(&["SET", "big", &big]).await, ok(), "{}", context);
        request.extend(std::iter::repeat(filler.as_str()).take(20));
        assert_eq!(c.call(&request).await, Value::Int(28), "{}", context);

        // AUTH and a large request written together: the request is read
        // with the limits that hold after the AUTH.
        let mut c = server.connect().await;
        let mut batch = resp(&["AUTH", PASSWORD]);
        batch.extend_from_slice(&resp(&["SET", "big2", &big]));
        batch.extend_from_slice(&resp(&["GET", "big2"]));
        c.send(&batch).await;
        assert_eq!(c.reply().await, ok(), "{}", context);
        assert_eq!(c.reply().await, ok(), "{}", context);
        assert_eq!(c.reply().await, bulk(&big), "{}", context);

        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// Connection commands
// ---------------------------------------------------------------------------

fn hello_reply() -> Value {
    Value::Array(vec![
        bulk("server"),
        bulk("diskdb"),
        bulk("version"),
        bulk(env!("CARGO_PKG_VERSION")),
        bulk("proto"),
        Value::Int(2),
        bulk("id"),
        Value::Int(0),
        bulk("mode"),
        bulk("standalone"),
        bulk("role"),
        bulk("master"),
        bulk("modules"),
        Value::Array(vec![]),
    ])
}

#[tokio::test]
async fn hello_negotiates_resp2_only() {
    for kind in KINDS {
        let server = start(kind).await;
        let mut c = server.connect().await;
        assert_eq!(c.call(&["HELLO"]).await, hello_reply(), "{:?}", kind);
        assert_eq!(c.call(&["HELLO", "2"]).await, hello_reply(), "{:?}", kind);
        assert_eq!(c.call(&["hello", "2", "SETNAME", "my client"]).await, hello_reply(), "{:?}", kind);
        assert_eq!(c.call(&["HELLO", "3"]).await, error(NOPROTO), "{:?}", kind);
        assert_eq!(c.call(&["HELLO", "1"]).await, error(NOPROTO), "{:?}", kind);
        assert_eq!(c.call(&["HELLO", "4"]).await, error(NOPROTO), "{:?}", kind);
        assert_eq!(
            c.call(&["HELLO", "two"]).await,
            error("ERR Protocol error: HELLO protocol version is not an integer"),
            "{:?}",
            kind
        );
        assert_eq!(c.call(&["HELLO", "2", "AUTH", "default"]).await, error("ERR Protocol error: Syntax error in HELLO"), "{:?}", kind);
        assert_eq!(c.call(&["HELLO", "2", "BOGUS"]).await, error("ERR Protocol error: Syntax error in HELLO"), "{:?}", kind);
        // No password is configured, so there is nothing to authenticate with.
        assert_eq!(
            c.call(&["HELLO", "2", "AUTH", "default", "x"]).await,
            error("ERR AUTH called without any password configured. Are you sure your configuration is correct?"),
            "{:?}",
            kind
        );
        // After a refused HELLO 3 the connection carries on in RESP2.
        c.assert_usable().await;
        // Harmless over the line protocol too.
        assert_eq!(c.line("HELLO 3").await, format!("ERROR: {}", NOPROTO), "{:?}", kind);
        c.send(b"HELLO\n").await;
        assert_eq!(c.read_line().await.unwrap(), "server", "{:?}", kind);
        for _ in 0..12 {
            c.read_line().await.unwrap();
        }
        assert_eq!(c.read_line().await.unwrap(), "(empty array)", "{:?}", kind);
        c.assert_usable().await;
        server.shut_down().await;
    }
}

#[tokio::test]
async fn hello_with_auth_authenticates_the_connection() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} over {:?}", kind, transport);
        let server = start_with(kind, transport, Some(PASSWORD), |_| {}).await;

        // Without AUTH, HELLO is refused like any other command.
        let mut c = server.connect().await;
        assert_eq!(c.call(&["HELLO"]).await, error(NOAUTH), "{}", context);
        assert_eq!(c.call(&["HELLO", "2"]).await, error(NOAUTH), "{}", context);
        assert_eq!(c.call(&["HELLO", "2", "SETNAME", "x"]).await, error(NOAUTH), "{}", context);
        // Version 3 is refused before authentication is looked at, so that
        // a client can fall back; it does not authenticate.
        assert_eq!(c.call(&["HELLO", "3"]).await, error(NOPROTO), "{}", context);
        assert_eq!(c.call(&["HELLO", "3", "AUTH", "default", PASSWORD]).await, error(NOPROTO), "{}", context);
        assert_eq!(c.call(&["PING"]).await, error(NOAUTH), "{}", context);

        assert_eq!(c.call(&["HELLO", "2", "AUTH", "default", "wrong"]).await, error(WRONGPASS), "{}", context);
        assert_eq!(c.call(&["HELLO", "2", "AUTH", "admin", PASSWORD]).await, error(WRONGPASS), "{}", context);
        assert_eq!(c.call(&["PING"]).await, error(NOAUTH), "{}", context);

        assert_eq!(c.call(&["HELLO", "2", "AUTH", "default", PASSWORD]).await, hello_reply(), "{}", context);
        c.assert_usable().await;
        assert_eq!(c.call(&["HELLO"]).await, hello_reply(), "{}", context);

        // With SETNAME after AUTH, as redis clients send it.
        let mut c = server.connect().await;
        assert_eq!(
            c.call(&["HELLO", "2", "AUTH", "default", PASSWORD, "SETNAME", "app"]).await,
            hello_reply(),
            "{}",
            context
        );
        c.assert_usable().await;
        server.shut_down().await;
    }
}

#[tokio::test]
async fn quit_replies_and_closes() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} over {:?}", kind, transport);
        let server = start_with(kind, transport, None, |_| {}).await;

        let mut c = server.connect().await;
        assert_eq!(c.call(&["SET", "k", "v"]).await, ok(), "{}", context);
        // What follows QUIT in the same write is not executed.
        let mut batch = resp(&["QUIT"]);
        batch.extend_from_slice(&resp(&["SET", "after-quit", "1"]));
        c.send(&batch).await;
        assert_eq!(c.reply().await, ok(), "{}", context);
        c.assert_closed().await;
        assert_eq!(server.stored("after-quit").await, None, "{}", context);

        // Over the line protocol.
        let mut c = server.connect().await;
        assert_eq!(c.line("quit").await, "OK", "{}", context);
        c.assert_closed().await;

        server.connect().await.assert_usable().await;
        server.shut_down().await;
    }
}

#[tokio::test]
async fn select_client_command_and_unknown_commands() {
    for kind in KINDS {
        let server = start(kind).await;
        let mut c = server.connect().await;

        assert_eq!(c.call(&["SELECT", "0"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["SELECT", "1"]).await, error("ERR DB index is out of range"), "{:?}", kind);
        assert_eq!(c.call(&["SELECT", "-1"]).await, error("ERR DB index is out of range"), "{:?}", kind);
        assert_eq!(c.call(&["SELECT", "x"]).await, error("ERR Protocol error: Invalid DB index"), "{:?}", kind);
        assert!(matches!(c.call(&["SELECT"]).await, Value::Error(_)), "{:?}", kind);

        assert_eq!(c.call(&["CLIENT", "SETNAME", "my app"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["CLIENT", "SETINFO", "LIB-NAME", "redis-py"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["client", "setinfo", "lib-ver", "5.0"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["CLIENT", "GETNAME"]).await, Value::Nil, "{:?}", kind);
        assert_eq!(c.call(&["CLIENT", "ID"]).await, Value::Int(0), "{:?}", kind);
        assert_eq!(c.call(&["CLIENT", "KILL", "x"]).await, error("ERR unknown CLIENT subcommand 'KILL'"), "{:?}", kind);
        assert!(matches!(c.call(&["CLIENT"]).await, Value::Error(_)), "{:?}", kind);

        assert_eq!(c.call(&["COMMAND"]).await, Value::Array(vec![]), "{:?}", kind);
        assert_eq!(c.call(&["COMMAND", "DOCS"]).await, Value::Array(vec![]), "{:?}", kind);
        assert_eq!(c.call(&["command", "docs", "get"]).await, Value::Array(vec![]), "{:?}", kind);
        assert_eq!(c.call(&["COMMAND", "COUNT"]).await, Value::Int(0), "{:?}", kind);

        assert_eq!(c.call(&["NOSUCHCOMMAND", "a", "b"]).await, error("ERR unknown command 'NOSUCHCOMMAND'"), "{:?}", kind);
        assert_eq!(c.call(&["subscribe", "ch"]).await, error("ERR unknown command 'subscribe'"), "{:?}", kind);
        assert_eq!(c.call(&[""]).await, error("ERR unknown command ''"), "{:?}", kind);
        let long_name = "N".repeat(1000);
        assert_eq!(
            c.call(&[long_name.as_str()]).await,
            error(&format!("ERR unknown command '{}'", "N".repeat(64))),
            "{:?}",
            kind
        );

        // The line protocol accepts them too, with its own reply format.
        assert_eq!(c.line("SELECT 0").await, "OK", "{:?}", kind);
        assert_eq!(c.line("CLIENT SETNAME x").await, "OK", "{:?}", kind);
        assert_eq!(c.line("CLIENT GETNAME").await, "(nil)", "{:?}", kind);
        assert_eq!(c.line("COMMAND").await, "(empty array)", "{:?}", kind);
        c.assert_usable().await;
        server.shut_down().await;
    }
}

#[tokio::test]
async fn connection_commands_need_authentication() {
    let refused: [&[&str]; 14] = [
        &["PING"],
        &["PING", "message"],
        &["ECHO", "message"],
        &["QUIT"],
        &["HELLO"],
        &["HELLO", "2"],
        &["SELECT", "0"],
        &["CLIENT", "SETNAME", "x"],
        &["CLIENT", "SETINFO", "LIB-NAME", "x"],
        &["CLIENT", "GETNAME"],
        &["CLIENT", "ID"],
        &["COMMAND"],
        &["COMMAND", "DOCS"],
        &["NOSUCHCOMMAND"],
    ];
    for kind in KINDS {
        let server = start_with(kind, Transport::Tcp, Some(PASSWORD), |_| {}).await;
        let mut c = server.connect().await;
        for request in refused {
            assert_eq!(c.call(request).await, error(NOAUTH), "{:?} {:?}", kind, request);
        }
        // Nothing is said about a request that cannot be decoded either.
        assert_eq!(c.call_bytes(&[b"GET", &[0xff]]).await, error(NOAUTH), "{:?}", kind);
        assert_eq!(c.call(&["GET"]).await, error(NOAUTH), "{:?}", kind);
        // QUIT was refused, so the connection is still open.
        assert_eq!(c.line("QUIT").await, format!("ERROR: {}", NOAUTH), "{:?}", kind);

        assert_eq!(c.call(&["AUTH", PASSWORD]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["SELECT", "0"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["CLIENT", "SETNAME", "x"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["COMMAND", "DOCS"]).await, Value::Array(vec![]), "{:?}", kind);
        assert_eq!(c.call(&["NOSUCHCOMMAND"]).await, error("ERR unknown command 'NOSUCHCOMMAND'"), "{:?}", kind);
        assert_eq!(c.call(&["QUIT"]).await, ok(), "{:?}", kind);
        c.assert_closed().await;
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

#[tokio::test]
async fn auth_over_resp_on_every_server_and_transport() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} over {:?}", kind, transport);
        let server = start_with(kind, transport, Some(PASSWORD), |_| {}).await;
        let mut c = server.connect().await;

        assert_eq!(c.call(&["SET", "early", "1"]).await, error(NOAUTH), "{}", context);
        assert_eq!(c.call(&["AUTH", "not-the-password"]).await, error(WRONGPASS), "{}", context);
        assert_eq!(c.call(&["AUTH", "default", "not-the-password"]).await, error(WRONGPASS), "{}", context);
        assert_eq!(c.call(&["AUTH", "admin", PASSWORD]).await, error(WRONGPASS), "{}", context);
        // A password that only RESP could carry is simply wrong.
        assert_eq!(c.call(&["AUTH", &format!("{} ", PASSWORD)]).await, error(WRONGPASS), "{}", context);
        assert!(matches!(c.call(&["AUTH"]).await, Value::Error(_)), "{}", context);
        assert_eq!(c.call(&["GET", "early"]).await, error(NOAUTH), "{}", context);
        assert_eq!(server.stored("early").await, None, "{}", context);

        assert_eq!(c.call(&["auth", PASSWORD]).await, ok(), "{}", context);
        assert_eq!(c.call(&["SET", "late", "1"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["AUTH", "default", PASSWORD]).await, ok(), "{}", context);

        // Authentication is per connection, whatever the protocol.
        let mut other = server.connect().await;
        assert_eq!(other.call(&["GET", "late"]).await, error(NOAUTH), "{}", context);
        assert_eq!(other.line(&format!("AUTH {}", PASSWORD)).await, "OK", "{}", context);
        assert_eq!(other.call(&["GET", "late"]).await, bulk("1"), "{}", context);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn auth_inside_a_pipelined_resp_batch_applies_to_the_requests_after_it_only() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} over {:?}", kind, transport);
        let server = start_with(kind, transport, Some(PASSWORD), |_| {}).await;
        let mut c = server.connect().await;
        let mut batch = resp(&["SET", "before", "1"]);
        batch.extend_from_slice(&resp(&["AUTH", "wrong"]));
        batch.extend_from_slice(&resp(&["SET", "between", "1"]));
        batch.extend_from_slice(&resp(&["AUTH", PASSWORD]));
        batch.extend_from_slice(&resp(&["SET", "after", "1"]));
        batch.extend_from_slice(b"GET after\n");
        batch.extend_from_slice(&resp(&["GET", "before"]));
        c.send(&batch).await;
        assert_eq!(c.reply().await, error(NOAUTH), "{}", context);
        assert_eq!(c.reply().await, error(WRONGPASS), "{}", context);
        assert_eq!(c.reply().await, error(NOAUTH), "{}", context);
        assert_eq!(c.reply().await, ok(), "{}", context);
        assert_eq!(c.reply().await, ok(), "{}", context);
        assert_eq!(c.read_line().await.unwrap(), "1", "{}", context);
        assert_eq!(c.reply().await, Value::Nil, "{}", context);
        assert_eq!(server.stored("before").await, None, "{}", context);
        assert_eq!(server.stored("between").await, None, "{}", context);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn five_failed_resp_auths_close_the_connection_and_only_that_connection() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} over {:?}", kind, transport);
        let server = start_with(kind, transport, Some(PASSWORD), |_| {}).await;
        let mut bystander = server.connect().await;
        assert_eq!(bystander.call(&["AUTH", PASSWORD]).await, ok(), "{}", context);

        // One at a time, mixing AUTH and HELLO AUTH.
        let mut c = server.connect().await;
        for attempt in 0..5 {
            let reply = if attempt % 2 == 0 {
                c.call(&["AUTH", "wrong"]).await
            } else {
                c.call(&["HELLO", "2", "AUTH", "default", "wrong"]).await
            };
            assert_eq!(reply, error(WRONGPASS), "{} attempt {}", context, attempt);
        }
        c.assert_closed().await;

        // All in one write, with the right password behind them.
        let mut c = server.connect().await;
        let mut batch = resp(&["AUTH", "wrong"]).repeat(5);
        batch.extend_from_slice(&resp(&["AUTH", PASSWORD]));
        batch.extend_from_slice(&resp(&["SET", "behind-lockout", "1"]));
        c.send_ignoring_errors(&batch).await;
        for attempt in 0..5 {
            assert_eq!(c.reply().await, error(WRONGPASS), "{} attempt {}", context, attempt);
        }
        c.assert_closed().await;
        assert_eq!(server.stored("behind-lockout").await, None, "{}", context);

        bystander.assert_usable().await;
        let mut fresh = server.connect().await;
        assert_eq!(fresh.call(&["AUTH", PASSWORD]).await, ok(), "{}", context);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// Shutdown and idle connections
// ---------------------------------------------------------------------------

#[tokio::test]
async fn graceful_shutdown_closes_a_connection_with_a_half_sent_resp_request() {
    for (kind, transport) in all_setups() {
        let context = format!("{:?} over {:?}", kind, transport);
        let server = start_with(kind, transport, None, |_| {}).await;
        let storage = server.storage.clone();

        let mut half = server.connect().await;
        assert_eq!(half.call(&["SET", "done", "1"]).await, ok(), "{}", context);
        half.send(b"*3\r\n$3\r\nSET\r\n$4\r\nhalf\r\n$10\r\n12345").await;
        // The reply shows the server has processed everything before this
        // point on another connection; the half request is in flight.
        let mut idle = server.connect().await;
        idle.assert_usable().await;

        // The grace period is an hour: shutdown returns only if both
        // connections close by themselves.
        server.shut_down().await;
        half.assert_closed().await;
        idle.assert_closed().await;
        assert!(storage.get("done").await.unwrap().is_some(), "{}", context);
        assert!(storage.get("half").await.unwrap().is_none(), "{}: a half-sent request was executed", context);
    }
}

#[tokio::test]
async fn an_idle_connection_inside_a_resp_request_is_closed() {
    for kind in KINDS {
        let server = start_with(kind, Transport::Tcp, None, |c| c.idle_timeout_secs = 1).await;
        let mut c = server.connect().await;
        // If the timeout wins the race with this write the outcome is the same.
        c.send_ignoring_errors(b"*3\r\n$3\r\nSET\r\n$4\r\nidle\r\n$10\r\n12345").await;
        c.assert_closed().await;
        assert_eq!(server.stored("idle").await, None, "{:?}", kind);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// Error replies before a close
// ---------------------------------------------------------------------------

/// How much a client keeps sending behind the request that makes the server
/// close. More than the server reads ahead, so some of it is still unread
/// when the server decides to close.
const TRAILING_BYTES: usize = 256 * 1024;

/// One way of making the server reply and then close the connection.
struct ClosingCase {
    name: &'static str,
    password: Option<&'static str>,
    max_line_bytes: Option<usize>,
    /// What the client sends, followed by `TRAILING_BYTES` more.
    request: Vec<u8>,
    /// Filler for the trailing bytes.
    trailing: &'static [u8],
    /// The replies that must arrive, as raw bytes.
    expected: String,
}

fn closing_cases() -> Vec<ClosingCase> {
    let ping = b"*1\r\n$4\r\nPING\r\n";
    let wrongpass = format!("-{}\r\n", WRONGPASS);
    vec![
        ClosingCase {
            name: "malformed RESP",
            password: None,
            max_line_bytes: None,
            request: [resp(&["SET", "before", "1"]), b"*1\r\n:1\r\n".to_vec()].concat(),
            trailing: ping,
            expected: "+OK\r\n-ERR Protocol error: expected '$', got ':'\r\n".to_string(),
        },
        ClosingCase {
            name: "over-long line",
            password: None,
            max_line_bytes: Some(1024),
            request: b"SET before 1\nSET long ".to_vec(),
            trailing: b"x",
            expected: "OK\nERROR: Protocol error: line exceeds 1024 bytes\n".to_string(),
        },
        ClosingCase {
            name: "request over the unauthenticated limits",
            password: Some(PASSWORD),
            max_line_bytes: None,
            request: b"*11\r\n".to_vec(),
            trailing: ping,
            expected: "-ERR Protocol error: unauthenticated multibulk length\r\n".to_string(),
        },
        ClosingCase {
            name: "AUTH lockout",
            password: Some(PASSWORD),
            max_line_bytes: None,
            request: resp(&["AUTH", "wrong"]).repeat(5),
            trailing: ping,
            expected: wrongpass.repeat(5),
        },
        ClosingCase {
            name: "AUTH lockout, line protocol",
            password: Some(PASSWORD),
            max_line_bytes: None,
            request: b"AUTH wrong\n".repeat(5),
            trailing: b"PING\n",
            expected: format!("ERROR: {}\n", WRONGPASS).repeat(5),
        },
    ]
}

/// Run `case` `attempts` times and return how often the replies did not
/// arrive complete.
///
/// With `two_writes` the trailing bytes are a second write, sent right after
/// the request; otherwise everything is one write.
async fn lost_replies(kind: Kind, transport: Transport, case: &ClosingCase, two_writes: bool, attempts: usize) -> usize {
    let server = start_with(kind, transport, case.password, |c| {
        if let Some(max) = case.max_line_bytes {
            c.max_line_bytes = max;
        }
    })
    .await;
    let mut data = case.request.clone();
    while data.len() < case.request.len() + TRAILING_BYTES {
        data.extend_from_slice(case.trailing);
    }

    let mut lost = 0;
    for _ in 0..attempts {
        let mut c = server.connect().await;
        // The server finds the reason to close at the start of the data
        // while the rest is still on its way or unread. The writes may
        // fail once the server has closed; only the replies matter.
        if two_writes {
            c.send_ignoring_errors(&data[..case.request.len()]).await;
            c.send_ignoring_errors(&data[case.request.len()..]).await;
        } else {
            c.send_ignoring_errors(&data).await;
        }
        let mut replies = vec![0; case.expected.len()];
        let complete = matches!(timeout(DEADLINE, c.reader.read_exact(&mut replies)).await, Ok(Ok(_)));
        if !complete || replies != case.expected.as_bytes() {
            lost += 1;
            continue;
        }
        // Dropping the client here closes the connection, which ends the
        // server's wait for more input.
    }
    server.shut_down().await;
    lost
}

/// A reply that the server sends just before it closes a connection must
/// reach a client that is still sending.
///
/// Closing a socket while input is unread, or receiving input after the
/// close, makes the kernel reset the connection, and a reset can discard a
/// reply the client has not read yet. The server therefore keeps reading
/// for a short while around the close. Over TLS it has to do that before it
/// ends the session, because nothing can be read from the session after.
///
/// The server discards up to 1 MiB for up to half a second; this test sends
/// a quarter of that in one write over loopback.
#[tokio::test]
async fn replies_before_a_close_reach_a_client_that_is_still_sending() {
    for case in closing_cases() {
        for (kind, transport) in all_setups() {
            for two_writes in [false, true] {
                let lost = lost_replies(kind, transport, &case, two_writes, 5).await;
                assert_eq!(
                    lost, 0,
                    "{}, {:?} over {:?}, two writes: {}: replies lost in {} of 5 attempts",
                    case.name, kind, transport, two_writes, lost
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Garbage
// ---------------------------------------------------------------------------

/// xorshift64*: a fixed sequence for a given seed.
struct Prng(u64);

impl Prng {
    fn new(seed: u64) -> Self {
        Prng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 16
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    /// Bytes that look enough like requests to get past the first checks.
    fn garbage(&mut self) -> Vec<u8> {
        const FRAGMENTS: [&[u8]; 22] = [
            b"*", b"$", b"\r\n", b"\n", b"\r", b"*1\r\n", b"*2\r\n", b"*3\r\n", b"$3\r\n", b"$0\r\n", b"$-1\r\n",
            b"*-1\r\n", b"*0\r\n", b"SET", b"GET", b"PING", b"AUTH", b"HELLO", b" ", b"key", b"7", b"-",
        ];
        let mut out = Vec::new();
        for _ in 0..1 + self.below(80) {
            match self.below(4) {
                0 => out.push(self.next() as u8),
                1 => out.extend_from_slice(self.next().to_string().as_bytes()),
                _ => out.extend_from_slice(FRAGMENTS[self.below(FRAGMENTS.len())]),
            }
        }
        out
    }
}

#[tokio::test]
async fn pseudo_random_bytes_never_hang_a_connection_or_harm_the_server() {
    for kind in KINDS {
        for password in [None, Some(PASSWORD)] {
            let server = start_with(kind, Transport::Tcp, password, |_| {}).await;
            let mut prng = Prng::new(0xD15C_DB00 + password.is_some() as u64);
            for round in 0..150 {
                let garbage = prng.garbage();
                let stream = TcpStream::connect(("127.0.0.1", server.port.unwrap())).await.unwrap();
                let (mut reader, mut writer) = stream.into_split();
                // The server may close while this is still being written.
                let split = prng.below(garbage.len() + 1);
                let _ = writer.write_all(&garbage[..split]).await;
                let _ = writer.write_all(&garbage[split..]).await;
                let _ = writer.shutdown().await;
                // Whatever the bytes were, the server finishes with the
                // connection once the input ends.
                let mut replies = Vec::new();
                let _ = timeout(DEADLINE, reader.read_to_end(&mut replies)).await.unwrap_or_else(|_| {
                    panic!("{:?} round {}: no close after {:?}", kind, round, String::from_utf8_lossy(&garbage))
                });
            }

            // A fresh connection works as if nothing had happened.
            let mut c = server.connect().await;
            if let Some(password) = password {
                assert_eq!(c.call(&["AUTH", password]).await, ok(), "{:?}", kind);
            }
            assert_eq!(c.call(&["SET", "after garbage", "still\nhere"]).await, ok(), "{:?}", kind);
            assert_eq!(c.call(&["GET", "after garbage"]).await, bulk("still\nhere"), "{:?}", kind);
            server.shut_down().await;
        }
    }
}

// ---------------------------------------------------------------------------
// The Rust client and the binary
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_rust_client_reads_framed_replies() {
    for kind in KINDS {
        let server = start(kind).await;
        let client = OptimizedClient::connect(&format!("127.0.0.1:{}", server.port.unwrap())).await.unwrap();

        client.set("greeting", "hello\nwide  world").await.unwrap();
        assert_eq!(client.get("greeting").await.unwrap(), Some("hello\nwide  world".to_string()), "{:?}", kind);
        assert_eq!(client.get("missing").await.unwrap(), None, "{:?}", kind);
        assert!(client.ping().await.unwrap(), "{:?}", kind);

        let text = |value: &str| Response::String(Some(value.to_string()));
        let rpush = Request::RPush { key: "list".to_string(), values: vec!["a b".to_string(), "".to_string(), "c".to_string()] };
        assert_eq!(client.execute(rpush).await.unwrap(), Response::Integer(3), "{:?}", kind);
        let lrange = Request::LRange { key: "list".to_string(), start: 0, stop: -1 };
        assert_eq!(
            client.execute(lrange.clone()).await.unwrap(),
            Response::Array(vec![text("a b"), text(""), text("c")]),
            "{:?}",
            kind
        );
        let missing = Request::LRange { key: "none".to_string(), start: 0, stop: -1 };
        assert_eq!(client.execute(missing).await.unwrap(), Response::Array(vec![]), "{:?}", kind);

        let replies = client
            .execute_pipeline(vec![
                Request::Get { key: "greeting".to_string() },
                lrange,
                Request::Get { key: "list".to_string() },
                Request::Incr { key: "n".to_string() },
                Request::Get { key: "missing".to_string() },
            ])
            .await
            .unwrap();
        assert_eq!(
            replies,
            vec![
                text("hello\nwide  world"),
                Response::Array(vec![text("a b"), text(""), text("c")]),
                Response::Error("WRONGTYPE Operation against a key holding the wrong kind of value".to_string()),
                Response::Integer(1),
                Response::Null,
            ],
            "{:?}",
            kind
        );
        server.shut_down().await;
    }
}

struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The real binary: RESP on its TCP port, and `DISKDB_MAX_REQUEST_BYTES`.
#[tokio::test]
async fn the_binary_speaks_resp_and_reads_the_request_limit_from_the_environment() {
    let dir = short_dir();
    let mut server = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_diskdb"))
            .env("DISKDB_PATH", dir.path().join("db"))
            .env("DISKDB_PORT", "0")
            .env("DISKDB_MAX_REQUEST_BYTES", "2048")
            .env_remove("DISKDB_BIND")
            .env_remove("DISKDB_TCP")
            .env_remove("DISKDB_UNIX_SOCKET")
            .env_remove("DISKDB_USE_TLS")
            .env_remove("DISKDB_PASSWORD")
            .env_remove("DISKDB_PASSWORD_FILE")
            .env_remove("DISKDB_MAX_LINE_BYTES")
            .env_remove("DISKDB_IDLE_TIMEOUT")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let port = common::wait_for_tcp_port(&mut server.0, DEADLINE);

    let mut c = Client::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
    assert_eq!(c.call(&["SET", "k", "a value\nwith a line break"]).await, ok());
    assert_eq!(c.call(&["GET", "k"]).await, bulk("a value\nwith a line break"));
    assert_eq!(c.line("PING").await, "PONG");
    assert_eq!(c.call(&["SET", "k", &"x".repeat(1000)]).await, ok());
    c.send(b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$4000\r\n").await;
    assert_eq!(c.reply().await, error("ERR Protocol error: request exceeds 2048 bytes"));
    c.assert_closed().await;
}

// ---------------------------------------------------------------------------
// Stream IDs, DEL counting and NaN scores
// ---------------------------------------------------------------------------

const INVALID_ID: &str = "ERR Invalid stream ID specified as stream command argument";
const ID_TOO_SMALL: &str = "ERR The ID specified in XADD is equal or smaller than the target stream top item";
const ID_ZERO: &str = "ERR The ID specified in XADD must be greater than 0-0";
const ID_EXHAUSTED: &str = "ERR The stream has exhausted the last possible ID, unable to add more items";
const NOT_A_FLOAT: &str = "ERR value is not a valid float";

/// A server of `kind` on a TCP port, whose commands read the time from the
/// returned clock.
async fn start_with_clock(kind: Kind, now_ms: u64) -> (Running, Arc<ManualClock>) {
    let dir = short_dir();
    let config = Config {
        server_port: 0,
        database_path: dir.path().join("db"),
        shutdown_timeout_secs: NO_ABORT_SECS,
        ..Config::default()
    };
    let storage = Arc::new(RocksDBStorage::new(&config.database_path).unwrap());
    let clock = Arc::new(ManualClock::new(now_ms));
    let executor = Arc::new(CommandExecutor::with_clock(storage.clone(), clock.clone()));
    let (shutdown, signal) = oneshot::channel::<()>();
    let signal = async move {
        let _ = signal.await;
    };
    let (port, task) = match kind {
        Kind::Basic => {
            let bound = Server::with_executor(config, executor).unwrap().bind().await.unwrap();
            (bound.local_addr().map(|a| a.port()), tokio::spawn(bound.serve_with_shutdown(signal)))
        }
        Kind::Optimized => {
            let bound = OptimizedServer::with_executor(config, executor).unwrap().bind().await.unwrap();
            (bound.local_addr().map(|a| a.port()), tokio::spawn(bound.serve_with_shutdown(signal)))
        }
    };
    (Running { _dir: dir, transport: Transport::Tcp, port, socket: None, cert: None, storage, shutdown, task }, clock)
}

#[tokio::test]
async fn stream_ids_follow_the_redis_rule_on_both_protocols() {
    for kind in KINDS {
        let (server, clock) = start_with_clock(kind, 1_700_000_000_000).await;
        let mut c = server.connect().await;

        // `*` takes the server's clock and never goes back.
        assert_eq!(c.call(&["XADD", "s", "*", "f", "a value"]).await, bulk("1700000000000-0"), "{:?}", kind);
        assert_eq!(c.line("XADD s * f v").await, "1700000000000-1", "{:?}", kind);
        clock.advance(7);
        assert_eq!(c.call(&["XADD", "s", "*", "f", "v"]).await, bulk("1700000000007-0"), "{:?}", kind);
        clock.set(5);
        assert_eq!(c.call(&["XADD", "s", "*", "f", "v"]).await, bulk("1700000000007-1"), "{:?}", kind);

        // Explicit IDs, `<ms>` and `<ms>-*`.
        assert_eq!(c.call(&["XADD", "s", "1700000000007-1", "f", "v"]).await, error(ID_TOO_SMALL), "{:?}", kind);
        assert_eq!(c.line("XADD s 1700000000007-1 f v").await, format!("ERROR: {}", ID_TOO_SMALL), "{:?}", kind);
        assert_eq!(c.call(&["XADD", "s", "5-5", "f", "v"]).await, error(ID_TOO_SMALL), "{:?}", kind);
        assert_eq!(c.call(&["XADD", "s", "1700000000007-2", "f", "v"]).await, bulk("1700000000007-2"), "{:?}", kind);
        assert_eq!(c.call(&["XADD", "s", "1700000000008", "f", "v"]).await, bulk("1700000000008-0"), "{:?}", kind);
        assert_eq!(c.call(&["XADD", "s", "1700000000008-*", "f", "v"]).await, bulk("1700000000008-1"), "{:?}", kind);
        assert_eq!(c.line("XADD s 1700000000008-* f v").await, "1700000000008-2", "{:?}", kind);
        assert_eq!(c.call(&["XADD", "s", "1700000000009-*", "f", "v"]).await, bulk("1700000000009-0"), "{:?}", kind);
        assert_eq!(c.call(&["XADD", "s", "1700000000008-*", "f", "v"]).await, error(ID_TOO_SMALL), "{:?}", kind);
        // Not canonical: accepted and made canonical.
        assert_eq!(c.call(&["XADD", "s", "001700000000010-01", "f", "v"]).await, bulk("1700000000010-1"), "{:?}", kind);
        assert_eq!(c.call(&["XADD", "s", "+1700000000011-+2", "f", "v"]).await, bulk("1700000000011-2"), "{:?}", kind);

        assert_eq!(c.call(&["XADD", "s", "0-0", "f", "v"]).await, error(ID_ZERO), "{:?}", kind);
        assert_eq!(c.call(&["XADD", "new", "0", "f", "v"]).await, error(ID_ZERO), "{:?}", kind);
        assert_eq!(c.line("XADD new 0-0 f v").await, format!("ERROR: {}", ID_ZERO), "{:?}", kind);
        // RESP can carry IDs the line protocol cannot: empty, with spaces.
        for invalid in ["", " ", "abc", " 5-1", "5-1 ", "5 - 1", "1-2-3", "5-", "-5", "-", "+", "**", "5--1", "18446744073709551616-1", "5-1\r\n"] {
            assert_eq!(c.call(&["XADD", "s", invalid, "f", "v"]).await, error(INVALID_ID), "{:?} {:?}", kind, invalid);
            assert_eq!(c.call(&["XADD", "new", invalid, "f", "v"]).await, error(INVALID_ID), "{:?} {:?}", kind, invalid);
        }
        assert_eq!(c.line("XADD s abc f v").await, format!("ERROR: {}", INVALID_ID), "{:?}", kind);
        assert_eq!(c.call(&["EXISTS", "new"]).await, Value::Int(0), "{:?}", kind);

        assert_eq!(c.call(&["XLEN", "s"]).await, Value::Int(11), "{:?}", kind);
        assert_eq!(c.line("XLEN s").await, "11", "{:?}", kind);
        let ids = |reply: Value| -> Vec<String> {
            match reply {
                Value::Array(items) => items
                    .iter()
                    .map(|entry| match entry {
                        Value::Array(parts) => match &parts[..] {
                            [Value::Bulk(id), Value::Array(fields)] if fields.len() == 2 => {
                                String::from_utf8(id.clone()).unwrap()
                            }
                            other => panic!("not an ID and its fields: {:?}", other),
                        },
                        other => panic!("not an entry: {:?}", other),
                    })
                    .collect(),
                other => panic!("unexpected XRANGE reply: {:?}", other),
            }
        };
        let all = [
            "1700000000000-0", "1700000000000-1", "1700000000007-0", "1700000000007-1", "1700000000007-2",
            "1700000000008-0", "1700000000008-1", "1700000000008-2", "1700000000009-0", "1700000000010-1",
            "1700000000011-2",
        ];
        assert_eq!(ids(c.call(&["XRANGE", "s", "-", "+"]).await), all, "{:?}", kind);
        assert_eq!(ids(c.call(&["XRANGE", "s", "1700000000007", "1700000000008"]).await), all[2..8], "{:?}", kind);
        assert_eq!(ids(c.call(&["XRANGE", "s", "1700000000008-1", "+", "COUNT", "2"]).await), all[6..8], "{:?}", kind);
        assert_eq!(ids(c.call(&["XRANGE", "s", "01700000000010", "+1700000000010-01"]).await), all[9..10], "{:?}", kind);
        assert_eq!(c.call(&["XRANGE", "s", "+", "-"]).await, Value::Array(vec![]), "{:?}", kind);
        // Over RESP each entry is an array of its ID and its fields; a
        // line prints the same entry as three lines.
        assert_eq!(
            c.call(&["XRANGE", "s", "-", "1700000000000-0"]).await,
            entries(&[("1700000000000-0", &["f", "a value"])]),
            "{:?}",
            kind
        );
        for (start, end) in [("abc", "+"), ("-", ""), ("-", "5-*"), ("(5", "+"), (" 5", "+")] {
            for key in ["s", "missing"] {
                assert_eq!(c.call(&["XRANGE", key, start, end]).await, error(INVALID_ID), "{:?} {} {:?} {:?}", kind, key, start, end);
            }
        }
        assert_eq!(c.line("XRANGE s abc +").await, format!("ERROR: {}", INVALID_ID), "{:?}", kind);

        // The last sequence number, then `*`; then the last ID of all.
        assert_eq!(
            c.call(&["XADD", "o", "1700000000020-18446744073709551615", "f", "v"]).await,
            bulk("1700000000020-18446744073709551615"),
            "{:?}",
            kind
        );
        assert_eq!(c.call(&["XADD", "o", "*", "f", "v"]).await, bulk("1700000000021-0"), "{:?}", kind);
        assert_eq!(
            c.call(&["XADD", "o", "18446744073709551615-18446744073709551615", "f", "v"]).await,
            bulk("18446744073709551615-18446744073709551615"),
            "{:?}",
            kind
        );
        assert_eq!(c.call(&["XADD", "o", "*", "f", "v"]).await, error(ID_EXHAUSTED), "{:?}", kind);
        assert_eq!(c.line("XADD o * f v").await, format!("ERROR: {}", ID_EXHAUSTED), "{:?}", kind);
        assert_eq!(c.call(&["XLEN", "o"]).await, Value::Int(3), "{:?}", kind);

        c.assert_usable().await;
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_stream_stored_with_free_form_ids_is_served() {
    // Only format 1 ever stored such a stream from a command, but both
    // formats can hold one (format 2 after a migration) and must serve it
    // the same way.
    for (kind, format) in KINDS.into_iter().flat_map(|kind| [(kind, 1), (kind, 2)]) {
        let server = start_with(kind, Transport::Tcp, None, |config| config.storage_format = format).await;
        assert_eq!(server.storage.format(), FormatMarker::for_new_database(format), "{:?}", kind);
        let entry = |id: &str, value: &str| StreamEntry {
            id: id.to_string(),
            timestamp: std::time::SystemTime::UNIX_EPOCH,
            fields: [("f".to_string(), value.to_string())].into_iter().collect(),
        };
        let legacy = DataType::Stream(vec![entry("event b", "1"), entry("7-0", "2"), entry("event a", "3"), entry("3", "4")]);
        server.storage.set("old", legacy).await.unwrap();

        let mut c = server.connect().await;
        assert_eq!(c.call(&["XLEN", "old"]).await, Value::Int(4), "{:?} format {}", kind, format);
        assert_eq!(
            c.call(&["XRANGE", "old", "-", "+"]).await,
            entries(&[("event b", &["f", "1"]), ("event a", &["f", "3"]), ("3", &["f", "4"]), ("7-0", &["f", "2"])]),
            "{:?} format {}",
            kind,
            format
        );
        assert_eq!(
            c.call(&["XRANGE", "old", "0", "+"]).await,
            entries(&[("3", &["f", "4"]), ("7-0", &["f", "2"])]),
            "{:?} format {}",
            kind,
            format
        );
        assert_eq!(c.call(&["XADD", "old", "7-0", "f", "5"]).await, error(ID_TOO_SMALL), "{:?} format {}", kind, format);
        assert_eq!(c.call(&["XADD", "old", "7-*", "f", "5"]).await, bulk("7-1"), "{:?} format {}", kind, format);
        assert_eq!(c.call(&["XLEN", "old"]).await, Value::Int(5), "{:?} format {}", kind, format);
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn del_counts_a_repeated_key_once_on_both_protocols() {
    for kind in KINDS {
        let server = start(kind).await;
        let mut c = server.connect().await;
        assert_eq!(c.call(&["SET", "a", "1"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["EXISTS", "a", "a"]).await, Value::Int(2), "{:?}", kind);
        assert_eq!(c.line("EXISTS a a a").await, "3", "{:?}", kind);
        assert_eq!(c.call(&["DEL", "a", "a"]).await, Value::Int(1), "{:?}", kind);
        assert_eq!(c.call(&["DEL", "a", "a"]).await, Value::Int(0), "{:?}", kind);
        assert_eq!(c.line("SET a 1").await, "OK", "{:?}", kind);
        assert_eq!(c.line("SET b 1").await, "OK", "{:?}", kind);
        assert_eq!(c.line("DEL a b a missing b").await, "2", "{:?}", kind);
        assert_eq!(c.call(&["EXISTS", "a", "b"]).await, Value::Int(0), "{:?}", kind);
        // Keys the line protocol cannot carry.
        assert_eq!(c.call(&["SET", "", "1"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["SET", "two words", "1"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["DEL", "", "two words", "", "two words", ""]).await, Value::Int(2), "{:?}", kind);
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn nan_scores_are_refused_on_both_protocols() {
    for kind in KINDS {
        let server = start(kind).await;
        let mut c = server.connect().await;
        for nan in ["nan", "NaN", "NAN", "-nan", "+nan"] {
            assert_eq!(c.call(&["ZADD", "z", nan, "m"]).await, error(NOT_A_FLOAT), "{:?} {}", kind, nan);
            assert_eq!(c.line(&format!("ZADD z {} m", nan)).await, format!("ERROR: {}", NOT_A_FLOAT), "{:?} {}", kind, nan);
        }
        assert_eq!(c.call(&["ZADD", "z", "1", "a", "nan", "m"]).await, error(NOT_A_FLOAT), "{:?}", kind);
        assert_eq!(c.call(&["EXISTS", "z"]).await, Value::Int(0), "{:?}", kind);
        assert_eq!(c.call(&["ZADD", "z", "inf", "top", "-inf", "bottom", "+inf", "top2"]).await, Value::Int(3), "{:?}", kind);
        assert_eq!(
            c.call(&["ZRANGE", "z", "0", "-1", "WITHSCORES"]).await,
            bulks(&["bottom", "-inf", "top", "inf", "top2", "inf"]),
            "{:?}",
            kind
        );
        assert_eq!(c.line("ZADD z infinity far").await, "1", "{:?}", kind);

        // Format 2, which a new database is in, cannot hold a NaN score
        // at all: the storage layer refuses one and stores nothing.
        assert_eq!(server.storage.format(), FormatMarker { format_version: 2, min_reader_version: 2 }, "{:?}", kind);
        let stored = DataType::SortedSet([("old".to_string(), f64::NAN), ("one".to_string(), 1.0)].into_iter().collect());
        let refused = server.storage.set("legacy", stored.clone()).await.unwrap_err().to_string();
        assert!(refused.contains("Storage format 2 cannot store a NaN score"), "{:?}: {}", kind, refused);
        assert_eq!(c.call(&["EXISTS", "legacy"]).await, Value::Int(0), "{:?}", kind);
        drop(c);
        server.shut_down().await;

        // A NaN stored by an earlier version, which can only be in a
        // format-1 database, is still readable, and a new one is refused.
        let server = start_with(kind, Transport::Tcp, None, |config| config.storage_format = 1).await;
        assert_eq!(server.storage.format(), FormatMarker { format_version: 1, min_reader_version: 1 }, "{:?}", kind);
        let mut c = server.connect().await;
        server.storage.set("legacy", stored).await.unwrap();
        assert_eq!(c.call(&["ZRANGE", "legacy", "0", "-1", "WITHSCORES"]).await, bulks(&["one", "1", "old", "NaN"]), "{:?}", kind);
        assert_eq!(c.call(&["ZSCORE", "legacy", "old"]).await, bulk("NaN"), "{:?}", kind);
        assert_eq!(c.call(&["ZADD", "legacy", "nan", "m"]).await, error(NOT_A_FLOAT), "{:?}", kind);
        assert_eq!(c.line("ZADD legacy nan m").await, format!("ERROR: {}", NOT_A_FLOAT), "{:?}", kind);
        assert_eq!(c.call(&["ZCARD", "legacy"]).await, Value::Int(2), "{:?}", kind);
        drop(c);
        server.shut_down().await;
    }
}

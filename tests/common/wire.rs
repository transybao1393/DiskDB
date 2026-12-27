//! A server of either kind inside the test process, and a client that
//! speaks both wire protocols to it, for tests of what goes over the wire.

use diskdb::commands::CommandExecutor;
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::{Config, OptimizedServer, Password, Result, Server};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

pub const DEADLINE: Duration = Duration::from_secs(60);

/// The two servers. Everything on the wire must be the same on both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Basic,
    Optimized,
}

pub const KINDS: [Kind; 2] = [Kind::Basic, Kind::Optimized];

/// Every server kind with every storage format.
pub fn kinds_and_formats() -> Vec<(Kind, u32)> {
    KINDS.iter().flat_map(|kind| [(*kind, 1), (*kind, 2)]).collect()
}

/// One RESP2 reply.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Simple(String),
    Error(String),
    Int(i64),
    Bulk(Vec<u8>),
    /// The null bulk string, `$-1`.
    Nil,
    /// The null array, `*-1`.
    NilArray,
    Array(Vec<Value>),
}

impl Value {
    /// The text of a bulk or simple string.
    pub fn text(&self) -> String {
        match self {
            Value::Bulk(bytes) => String::from_utf8(bytes.clone()).expect("the reply is not UTF-8"),
            Value::Simple(text) => text.clone(),
            other => panic!("not a string reply: {:?}", other),
        }
    }

    pub fn int(&self) -> i64 {
        match self {
            Value::Int(value) => *value,
            other => panic!("not an integer reply: {:?}", other),
        }
    }

    pub fn items(&self) -> &[Value] {
        match self {
            Value::Array(items) => items,
            other => panic!("not an array reply: {:?}", other),
        }
    }

    /// The message of an error reply.
    pub fn error(&self) -> &str {
        match self {
            Value::Error(message) => message,
            other => panic!("not an error reply: {:?}", other),
        }
    }
}

pub fn ok() -> Value {
    Value::Simple("OK".to_string())
}

pub fn bulk(text: &str) -> Value {
    Value::Bulk(text.as_bytes().to_vec())
}

pub fn bulks(items: &[&str]) -> Value {
    Value::Array(items.iter().map(|item| bulk(item)).collect())
}

/// An array of bulk strings and nils.
pub fn maybe_bulks(items: &[Option<&str>]) -> Value {
    Value::Array(items.iter().map(|item| item.map_or(Value::Nil, bulk)).collect())
}

/// Encode a request as a RESP array of bulk strings.
pub fn resp(args: &[&str]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out
}

fn read_value<'a>(reader: &'a mut BufReader<OwnedReadHalf>) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + 'a>> {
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
                let count: i64 = text.parse().expect("bad array length");
                if count < 0 {
                    assert_eq!(count, -1);
                    return Some(Value::NilArray);
                }
                let mut items = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    items.push(read_value(reader).await.expect("truncated array reply"));
                }
                Value::Array(items)
            }
            other => panic!("unexpected reply type {:?} in {:?}", other as char, String::from_utf8_lossy(&line)),
        })
    })
}

/// A TCP client that speaks both protocols.
pub struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Client {
    pub async fn connect(addr: SocketAddr) -> Client {
        let stream = TcpStream::connect(addr).await.expect("cannot connect to the server");
        stream.set_nodelay(true).unwrap();
        let (reader, writer) = stream.into_split();
        Client { reader: BufReader::new(reader), writer }
    }

    pub async fn send(&mut self, data: &[u8]) {
        timeout(DEADLINE, self.writer.write_all(data)).await.expect("write timed out").unwrap();
    }

    /// Read one RESP reply. `None` means the server closed the connection.
    pub async fn read(&mut self) -> Option<Value> {
        timeout(DEADLINE, read_value(&mut self.reader)).await.expect("no reply and no close")
    }

    /// Send one RESP request and read its reply.
    pub async fn call(&mut self, args: &[&str]) -> Value {
        self.send(&resp(args)).await;
        self.read().await.expect("server closed the connection instead of replying")
    }

    /// Send `request` and return exactly as many reply bytes as `expected`
    /// has, for comparing a reply byte by byte.
    pub async fn wire(&mut self, request: &[u8], expected: &str) -> String {
        self.send(request).await;
        let mut data = vec![0; expected.len()];
        timeout(DEADLINE, self.reader.read_exact(&mut data))
            .await
            .expect("timed out waiting for the reply bytes")
            .unwrap_or_else(|e| panic!("connection ended while expecting {:?}: {}", expected, e));
        String::from_utf8_lossy(&data).into_owned()
    }

    pub async fn read_line(&mut self) -> String {
        let mut line = String::new();
        match timeout(DEADLINE, self.reader.read_line(&mut line)).await.expect("no reply and no close") {
            Ok(n) if n > 0 => line.trim_end_matches('\n').to_string(),
            _ => panic!("server closed the connection instead of replying"),
        }
    }

    /// Send one line-protocol request and read one reply line.
    pub async fn line(&mut self, command: &str) -> String {
        self.send(format!("{}\n", command).as_bytes()).await;
        self.read_line().await
    }

    /// Send one line-protocol request and read `count` reply lines.
    pub async fn lines(&mut self, command: &str, count: usize) -> Vec<String> {
        self.send(format!("{}\n", command).as_bytes()).await;
        let mut lines = Vec::with_capacity(count);
        for _ in 0..count {
            lines.push(self.read_line().await);
        }
        lines
    }
}

/// A server running inside the test process on a database of its own.
pub struct Running {
    _dir: TempDir,
    pub kind: Kind,
    pub addr: SocketAddr,
    /// The address of the metrics endpoint, if the configuration asked for
    /// one.
    pub metrics_addr: Option<SocketAddr>,
    pub storage: Arc<RocksDBStorage>,
    pub executor: Arc<CommandExecutor>,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<Result<()>>,
}

impl Running {
    /// A connection on which the server has answered a `PING`: the server
    /// is serving, and has applied its configuration.
    pub async fn connect(&self) -> Client {
        let mut client = Client::connect(self.addr).await;
        assert_eq!(client.call(&["PING"]).await, Value::Simple("PONG".to_string()));
        client
    }

    /// A connection that has sent nothing yet.
    pub async fn connect_silently(&self) -> Client {
        Client::connect(self.addr).await
    }

    pub async fn shut_down(self) {
        self.shutdown.send(()).expect("the server stopped before it was told to");
        timeout(DEADLINE, self.task)
            .await
            .expect("the server did not stop after the signal")
            .expect("the server task panicked")
            .expect("shutdown failed");
    }
}

/// Start a server of `kind` on a new database in `format`, on a port the
/// operating system picks. `configure` may change the configuration before
/// the database is opened.
pub async fn start_with(kind: Kind, format: u32, password: Option<&str>, configure: impl FnOnce(&mut Config)) -> Running {
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        server_port: 0,
        database_path: dir.path().join("db"),
        storage_format: format,
        password: password.map(Password::new),
        ..Config::default()
    };
    configure(&mut config);

    let storage = Arc::new(RocksDBStorage::with_options(&config.database_path, &StorageOptions::from(&config)).unwrap());
    let executor = Arc::new(CommandExecutor::new(storage.clone()));
    let (shutdown, signal) = oneshot::channel::<()>();
    let signal = async move {
        let _ = signal.await;
    };
    let (addr, metrics_addr, task) = match kind {
        Kind::Basic => {
            let bound = Server::with_executor(config, executor.clone()).unwrap().bind().await.unwrap();
            (bound.local_addr().unwrap(), bound.metrics_addr(), tokio::spawn(bound.serve_with_shutdown(signal)))
        }
        Kind::Optimized => {
            let bound = OptimizedServer::with_executor(config, executor.clone()).unwrap().bind().await.unwrap();
            (bound.local_addr().unwrap(), bound.metrics_addr(), tokio::spawn(bound.serve_with_shutdown(signal)))
        }
    };
    Running { _dir: dir, kind, addr, metrics_addr, storage, executor, shutdown, task }
}

pub async fn start(kind: Kind, format: u32) -> Running {
    start_with(kind, format, None, |_| {}).await
}

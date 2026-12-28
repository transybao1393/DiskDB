//! A client that writes a whole pipeline before it reads any reply.
//!
//! The replies to the first requests fill the socket towards a client that
//! is still sending. A server that then waits for room without reading
//! leaves the client's send waiting for it in turn, for ever: over a Unix
//! socket 1,000 pipelined `GET`s were enough, over TCP 100,000. The servers
//! now take input in while a reply waits for room, up to
//! `max_request_bytes` of it.
//!
//! The clients here use blocking sockets on threads of their own and send
//! everything before they read anything, like redis-py's pipeline.

use diskdb::storage::rocksdb_storage::RocksDBStorage;
use diskdb::{Config, OptimizedServer, Server};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Only reached when the connection is stuck.
const STUCK: Duration = Duration::from_secs(60);
const COMMANDS: usize = 100_000;
const VALUE: &str = "0123456789abcdefghijklmnopqrstuvwxyz-0123456789abcdefghijklmnopqrstuvwxyz";

#[derive(Clone, Copy, Debug)]
enum Kind {
    Basic,
    Optimized,
}

struct Running {
    _dir: TempDir,
    port: u16,
    socket: PathBuf,
}

async fn start(kind: Kind, configure: impl FnOnce(&mut Config)) -> Running {
    let dir = TempDir::new().unwrap();
    // Socket paths are limited to about 100 bytes; the temporary directory
    // is short enough.
    let socket = dir.path().join("s");
    let mut config = Config {
        server_port: 0,
        database_path: dir.path().join("db"),
        unix_socket_path: Some(socket.clone()),
        ..Config::default()
    };
    configure(&mut config);
    let storage = Arc::new(RocksDBStorage::new(&config.database_path).unwrap());
    let port = match kind {
        Kind::Basic => {
            let bound = Server::new(config, storage).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _ = bound.serve().await;
            });
            port
        }
        Kind::Optimized => {
            let bound = OptimizedServer::new(config, storage).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _ = bound.serve().await;
            });
            port
        }
    };
    Running { _dir: dir, port, socket }
}

#[derive(Clone, Copy, Debug)]
enum Transport {
    Tcp,
    Unix,
}

#[derive(Clone, Copy, Debug)]
enum Protocol {
    Line,
    Resp,
}

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

fn connect(server: &Running, transport: Transport) -> Box<dyn Stream> {
    match transport {
        Transport::Tcp => {
            let stream = std::net::TcpStream::connect(("127.0.0.1", server.port)).unwrap();
            stream.set_write_timeout(Some(STUCK)).unwrap();
            stream.set_read_timeout(Some(STUCK)).unwrap();
            Box::new(stream)
        }
        Transport::Unix => {
            let stream = std::os::unix::net::UnixStream::connect(&server.socket).unwrap();
            stream.set_write_timeout(Some(STUCK)).unwrap();
            stream.set_read_timeout(Some(STUCK)).unwrap();
            Box::new(stream)
        }
    }
}

fn encode(protocol: Protocol, args: &[&str], out: &mut Vec<u8>) {
    match protocol {
        Protocol::Line => {
            out.extend_from_slice(args.join(" ").as_bytes());
            out.push(b'\n');
        }
        Protocol::Resp => {
            out.extend_from_slice(format!("*{}\r\n", args.len()).as_bytes());
            for arg in args {
                out.extend_from_slice(format!("${}\r\n{}\r\n", arg.len(), arg).as_bytes());
            }
        }
    }
}

/// Send `requests` in one piece, then read exactly `expected`. Panics, by
/// the socket timeouts, if either side of that gets stuck.
fn send_all_then_read(stream: &mut dyn Stream, requests: &[u8], expected: &[u8], what: &str) {
    let start = Instant::now();
    stream
        .write_all(requests)
        .unwrap_or_else(|e| panic!("{}: sending {} bytes got stuck after {:?}: {}", what, requests.len(), start.elapsed(), e));
    let mut replies = vec![0u8; expected.len()];
    stream
        .read_exact(&mut replies)
        .unwrap_or_else(|e| panic!("{}: reading {} bytes of replies got stuck: {}", what, expected.len(), e));
    // Not `assert_eq`: a failure would print megabytes.
    assert!(replies == expected, "{}: the replies are not the expected ones", what);
}

/// 100,000 `SET`s and then 100,000 `GET`s, each batch written in full
/// before any reply is read, over one transport in one protocol.
fn pipelines_complete(server: &Running, transport: Transport, protocol: Protocol) {
    let what = format!("{:?}/{:?}", transport, protocol);
    let mut stream = connect(server, transport);
    let (ok, value): (&[u8], Vec<u8>) = match protocol {
        Protocol::Line => (b"OK\n", format!("{}\n", VALUE).into_bytes()),
        Protocol::Resp => (b"+OK\r\n", format!("${}\r\n{}\r\n", VALUE.len(), VALUE).into_bytes()),
    };

    let mut sets = Vec::new();
    let mut gets = Vec::new();
    for i in 0..COMMANDS {
        let key = format!("{:?}:{:?}:{}", transport, protocol, i % 500);
        encode(protocol, &["SET", &key, VALUE], &mut sets);
        encode(protocol, &["GET", &key], &mut gets);
    }
    send_all_then_read(&mut *stream, &sets, &ok.repeat(COMMANDS), &format!("{}: {} SETs", what, COMMANDS));
    send_all_then_read(&mut *stream, &gets, &value.repeat(COMMANDS), &format!("{}: {} GETs", what, COMMANDS));

    // The connection is in step afterwards.
    let mut ping = Vec::new();
    encode(protocol, &["PING"], &mut ping);
    let pong: &[u8] = match protocol {
        Protocol::Line => b"PONG\n",
        Protocol::Resp => b"+PONG\r\n",
    };
    send_all_then_read(&mut *stream, &ping, pong, &format!("{}: PING afterwards", what));
}

async fn all_pipelines_complete(kind: Kind) {
    let server = Arc::new(start(kind, |_| {}).await);
    let mut clients = Vec::new();
    for transport in [Transport::Tcp, Transport::Unix] {
        for protocol in [Protocol::Line, Protocol::Resp] {
            let server = server.clone();
            clients.push(tokio::task::spawn_blocking(move || pipelines_complete(&server, transport, protocol)));
        }
    }
    for client in clients {
        client.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pipeline_written_in_full_before_reading_completes() {
    all_pipelines_complete(Kind::Basic).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pipeline_written_in_full_before_reading_completes_on_the_optimized_server() {
    all_pipelines_complete(Kind::Optimized).await;
}

/// What the server takes in ahead of time is bounded: from a client that
/// never reads it accepts about `max_request_bytes` and what the socket
/// buffers hold, and then stops reading, as it always did. Other
/// connections are not affected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_from_a_client_that_never_reads_is_bounded() {
    const LIMIT: usize = 1024 * 1024;
    // Far more than the limit and any socket buffer.
    const OFFERED: usize = 64 * 1024 * 1024;
    for kind in [Kind::Basic, Kind::Optimized] {
        // What this client can observe is what the kernel took from it, not
        // what the server read. On a loaded macOS machine the loopback
        // socket buffers now and then absorb everything offered while the
        // server has read next to nothing (measured: all 64 MiB taken, 650
        // commands executed, 17 MB resident). A server without a bound would
        // exceed the limit on every attempt, so the smallest of a few
        // attempts is what is checked.
        const ATTEMPTS: usize = 4;
        let mut least = usize::MAX;
        let mut kept = None;
        for _ in 0..ATTEMPTS {
            let server = start(kind, |config| config.max_request_bytes = LIMIT).await;
            let port = server.port;
            let accepted = tokio::task::spawn_blocking(move || {
                let mut setup = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                setup.write_all(format!("SET big {}\n", "v".repeat(100_000)).as_bytes()).unwrap();
                let mut ok = [0u8; 3];
                setup.read_exact(&mut ok).unwrap();

                let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
                let batch = b"GET big\n".repeat(8192);
                let mut accepted = 0usize;
                while accepted < OFFERED {
                    // A send that makes no progress for two seconds: the
                    // server has stopped reading.
                    match stream.write(&batch) {
                        Ok(count) => accepted += count,
                        Err(_) => break,
                    }
                }
                (accepted, stream)
            });
            let (accepted, held_open) = accepted.await.unwrap();
            least = least.min(accepted);
            kept = Some((server, held_open));
            // The limit, the read buffers and the kernel's socket buffers.
            if accepted < LIMIT + 24 * 1024 * 1024 {
                break;
            }
        }
        assert!(
            least < LIMIT + 24 * 1024 * 1024,
            "{:?}: at least {} bytes were accepted in each of {} attempts from a client that never reads, with a limit of {}",
            kind,
            least,
            ATTEMPTS,
            LIMIT
        );
        let (server, _held_open) = kept.unwrap();
        let port = server.port;

        let other = tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(STUCK)).unwrap();
            stream.write_all(b"PING\n").unwrap();
            let mut pong = [0u8; 5];
            stream.read_exact(&mut pong).unwrap();
            pong
        });
        assert_eq!(&other.await.unwrap(), b"PONG\n", "{:?}: another connection is served meanwhile", kind);
    }
}

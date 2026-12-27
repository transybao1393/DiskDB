//! End-to-end tests for TLS connections.
//!
//! Each test generates a throwaway self-signed certificate for `localhost`
//! with the `openssl` command-line tool, starts a server on a free port and
//! talks to it with a real TLS client.

use diskdb::storage::rocksdb_storage::RocksDBStorage;
use diskdb::{Config, OptimizedServer, Server};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_native_tls::TlsStream;

const IO_TIMEOUT: Duration = Duration::from_secs(5);

struct TestCert {
    cert: PathBuf,
    key: PathBuf,
}

/// Create a self-signed certificate and PKCS#8 key for `localhost` in `dir`.
fn generate_cert(dir: &Path) -> TestCert {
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

    TestCert { cert, key }
}

/// TLS on a port assigned by the operating system.
fn tls_config(dir: &Path, cert: &TestCert) -> Config {
    Config {
        server_port: 0,
        database_path: dir.join("db"),
        use_tls: true,
        cert_path: Some(cert.cert.clone()),
        key_path: Some(cert.key.clone()),
        ..Config::default()
    }
}

fn storage(config: &Config) -> Arc<RocksDBStorage> {
    Arc::new(RocksDBStorage::new(&config.database_path).unwrap())
}

/// Start the basic server with TLS on a port assigned by the operating
/// system. The listener is bound before this returns.
async fn start_tls_server() -> (TempDir, TestCert, u16) {
    let dir = TempDir::new().unwrap();
    let cert = generate_cert(dir.path());
    let config = tls_config(dir.path(), &cert);
    let bound = Server::new(config.clone(), storage(&config)).unwrap().bind().await.unwrap();
    let port = bound.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = bound.serve().await;
    });
    (dir, cert, port)
}

/// Connect with a client that trusts only the given certificate and checks
/// that it is valid for `localhost`.
async fn connect_trusting(
    port: u16,
    cert: &TestCert,
) -> Result<TlsStream<TcpStream>, native_tls::Error> {
    let pem = std::fs::read(&cert.cert).unwrap();
    let connector = native_tls::TlsConnector::builder()
        .disable_built_in_roots(true)
        .add_root_certificate(native_tls::Certificate::from_pem(&pem).unwrap())
        .build()
        .unwrap();
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    tokio_native_tls::TlsConnector::from(connector).connect("localhost", tcp).await
}

struct Client {
    stream: BufReader<TlsStream<TcpStream>>,
}

impl Client {
    async fn connect(port: u16, cert: &TestCert) -> Self {
        let stream = timeout(IO_TIMEOUT, connect_trusting(port, cert))
            .await
            .expect("TLS handshake timed out")
            .expect("TLS handshake failed");
        Self { stream: BufReader::new(stream) }
    }

    async fn send(&mut self, data: &str) {
        self.stream.get_mut().write_all(data.as_bytes()).await.unwrap();
        self.stream.get_mut().flush().await.unwrap();
    }

    async fn read_line(&mut self) -> String {
        let mut line = String::new();
        let n = timeout(IO_TIMEOUT, self.stream.read_line(&mut line))
            .await
            .expect("timed out waiting for a reply")
            .unwrap();
        assert!(n > 0, "server closed the connection");
        line.trim_end().to_string()
    }

    /// Send one command and return its single-line reply.
    async fn command(&mut self, cmd: &str) -> String {
        self.send(&format!("{}\n", cmd)).await;
        self.read_line().await
    }
}

#[tokio::test]
async fn commands_round_trip_over_tls() {
    let (_dir, cert, port) = start_tls_server().await;
    let mut client = Client::connect(port, &cert).await;

    assert_eq!(client.command("PING").await, "PONG");
    assert_eq!(client.command("SET greeting hello").await, "OK");
    assert_eq!(client.command("GET greeting").await, "hello");
    assert_eq!(client.command("INCR counter").await, "1");
    assert_eq!(client.command("GET missing").await, "(nil)");

    assert_eq!(client.command("RPUSH jobs a b c").await, "3");
    client.send("LRANGE jobs 0 -1\n").await;
    assert_eq!(client.read_line().await, "a");
    assert_eq!(client.read_line().await, "b");
    assert_eq!(client.read_line().await, "c");

    let error = client.command("GET jobs").await;
    assert!(error.starts_with("ERROR: WRONGTYPE"), "unexpected reply: {}", error);
    // The connection stays usable after an error reply.
    assert_eq!(client.command("PING").await, "PONG");
}

#[tokio::test]
async fn data_is_shared_between_tls_connections() {
    let (_dir, cert, port) = start_tls_server().await;

    let mut writer = Client::connect(port, &cert).await;
    assert_eq!(writer.command("SET shared value").await, "OK");
    drop(writer);

    let mut reader = Client::connect(port, &cert).await;
    assert_eq!(reader.command("GET shared").await, "value");
}

#[tokio::test]
async fn large_value_survives_tls_record_boundaries() {
    let (_dir, cert, port) = start_tls_server().await;
    let mut client = Client::connect(port, &cert).await;

    // Larger than one 16 KiB TLS record, so the line arrives in several reads.
    let value = "x".repeat(100_000);
    assert_eq!(client.command(&format!("SET big {}", value)).await, "OK");
    assert_eq!(client.command("GET big").await, value);
}

#[tokio::test]
async fn concurrent_tls_clients_do_not_lose_updates() {
    let (_dir, cert, port) = start_tls_server().await;
    let cert = Arc::new(cert);

    let mut tasks = Vec::new();
    for _ in 0..8 {
        let cert = cert.clone();
        tasks.push(tokio::spawn(async move {
            let mut client = Client::connect(port, &cert).await;
            for _ in 0..50 {
                client.command("INCR hits").await;
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }

    let mut client = Client::connect(port, &cert).await;
    assert_eq!(client.command("GET hits").await, "400");
}

#[tokio::test]
async fn plain_text_client_gets_no_reply_from_tls_server() {
    let (_dir, cert, port) = start_tls_server().await;

    let mut plain = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    plain.write_all(b"SET leaked secret\nPING\n").await.unwrap();
    let mut reply = Vec::new();
    // The server either closes the connection or sends a TLS alert; it must
    // not execute the commands. A timeout here also means no reply was sent.
    let _ = timeout(Duration::from_secs(2), plain.read_to_end(&mut reply)).await;
    let reply = String::from_utf8_lossy(&reply);
    assert!(!reply.contains("PONG") && !reply.contains("OK"), "got a plain-text reply: {:?}", reply);

    // The failed handshake must not affect the server, and the command sent
    // in plain text must not have run.
    let mut client = Client::connect(port, &cert).await;
    assert_eq!(client.command("GET leaked").await, "(nil)");
}

#[tokio::test]
async fn client_rejects_a_certificate_it_does_not_trust() {
    let (_dir, _cert, port) = start_tls_server().await;

    // A different self-signed certificate, so the server's is not trusted.
    let other_dir = TempDir::new().unwrap();
    let other_cert = generate_cert(other_dir.path());

    let result = timeout(IO_TIMEOUT, connect_trusting(port, &other_cert))
        .await
        .expect("TLS handshake timed out");
    assert!(result.is_err(), "handshake succeeded with an untrusted certificate");
}

#[tokio::test]
async fn optimized_server_serves_tls_and_pipelined_requests() {
    let dir = TempDir::new().unwrap();
    let cert = generate_cert(dir.path());
    let config = tls_config(dir.path(), &cert);
    let bound = OptimizedServer::new(config.clone(), storage(&config)).unwrap().bind().await.unwrap();
    let port = bound.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = bound.serve().await;
    });

    let mut client = Client::connect(port, &cert).await;

    // A single request is answered without waiting for more input.
    assert_eq!(client.command("PING").await, "PONG");

    // Many requests written at once are answered in order.
    let mut batch = String::new();
    for i in 0..150 {
        batch.push_str(&format!("SET key{} value{}\nGET key{}\n", i, i, i));
    }
    client.send(&batch).await;
    for i in 0..150 {
        assert_eq!(client.read_line().await, "OK");
        assert_eq!(client.read_line().await, format!("value{}", i));
    }
}

#[test]
fn tls_requires_certificate_and_key_paths() {
    let dir = TempDir::new().unwrap();
    let cert = generate_cert(dir.path());
    let base = tls_config(dir.path(), &cert);
    let storage = storage(&base);

    let no_cert = Config { cert_path: None, ..base.clone() };
    let err = Server::new(no_cert.clone(), storage.clone()).err().expect("missing cert_path accepted");
    assert!(err.to_string().contains("cert_path"), "unexpected error: {}", err);
    assert!(OptimizedServer::new(no_cert, storage.clone()).is_err());

    let no_key = Config { key_path: None, ..base.clone() };
    let err = Server::new(no_key.clone(), storage.clone()).err().expect("missing key_path accepted");
    assert!(err.to_string().contains("key_path"), "unexpected error: {}", err);
    assert!(OptimizedServer::new(no_key, storage).is_err());
}

#[test]
fn tls_rejects_missing_or_invalid_certificate_files() {
    let dir = TempDir::new().unwrap();
    let cert = generate_cert(dir.path());
    let base = tls_config(dir.path(), &cert);
    let storage = storage(&base);

    let missing = Config { cert_path: Some(dir.path().join("nope.pem")), ..base.clone() };
    assert!(Server::new(missing, storage.clone()).is_err(), "missing certificate file accepted");

    let garbage_path = dir.path().join("garbage.pem");
    std::fs::write(&garbage_path, "this is not a certificate").unwrap();
    let garbage = Config { cert_path: Some(garbage_path), ..base };
    assert!(Server::new(garbage, storage).is_err(), "invalid certificate accepted");

}

/// TLS applies to TCP only: with TLS on, the Unix socket still speaks plain
/// text, and both reach the same data.
#[cfg(unix)]
#[tokio::test]
async fn unix_socket_is_plain_text_when_tls_is_on() {
    for optimized in [false, true] {
        // A short path: socket paths are limited to about 100 bytes.
        let dir = tempfile::Builder::new().prefix("dk").tempdir_in("/tmp").unwrap();
        let cert = generate_cert(dir.path());
        let socket = dir.path().join("s.sock");
        let config = Config { unix_socket_path: Some(socket.clone()), ..tls_config(dir.path(), &cert) };
        let port = if optimized {
            let bound = OptimizedServer::new(config.clone(), storage(&config)).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _ = bound.serve().await;
            });
            port
        } else {
            let bound = Server::new(config.clone(), storage(&config)).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _ = bound.serve().await;
            });
            port
        };

        let mut tls = Client::connect(port, &cert).await;
        assert_eq!(tls.command("SET shared over-tls").await, "OK");

        let mut unix = BufReader::new(tokio::net::UnixStream::connect(&socket).await.unwrap());
        unix.get_mut().write_all(b"GET shared\nSET back over-unix\n").await.unwrap();
        for expected in ["over-tls", "OK"] {
            let mut line = String::new();
            timeout(IO_TIMEOUT, unix.read_line(&mut line))
                .await
                .expect("no plain-text reply on the Unix socket")
                .unwrap();
            assert_eq!(line.trim_end(), expected, "optimized: {}", optimized);
        }
        assert_eq!(tls.command("GET back").await, "over-unix");
    }
}

/// Start `kind` ("basic" or "optimized") with TLS and the given limits.
async fn start_tls_server_with(kind: &str, configure: impl FnOnce(&mut Config)) -> (TempDir, TestCert, u16) {
    let dir = TempDir::new().unwrap();
    let cert = generate_cert(dir.path());
    let mut config = tls_config(dir.path(), &cert);
    configure(&mut config);
    let port = match kind {
        "basic" => {
            let bound = Server::new(config.clone(), storage(&config)).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _ = bound.serve().await;
            });
            port
        }
        _ => {
            let bound = OptimizedServer::new(config.clone(), storage(&config)).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _ = bound.serve().await;
            });
            port
        }
    };
    (dir, cert, port)
}

/// Wait for the server to close `stream`; panics if it is still open after
/// `within`.
async fn assert_closed_by_server(stream: &mut TcpStream, within: Duration, what: &str) {
    let mut byte = [0u8; 1];
    match timeout(within, stream.read(&mut byte)).await {
        // End of stream, or a reset.
        Ok(Ok(0)) | Ok(Err(_)) => {}
        Ok(Ok(_)) => panic!("{}: the server sent data to a peer that never completed the handshake", what),
        Err(_) => panic!("{}: still open after {:?}", what, within),
    }
}

/// The start of a TLS 1.2 ClientHello record: its header announces 512
/// bytes, of which only a few follow.
const PARTIAL_CLIENT_HELLO: &[u8] = b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03";

/// Connections that never finish the TLS handshake fill every slot, are
/// closed once the handshake limit (here the idle timeout of one second)
/// has passed, and give their slots back.
///
/// They used to stay open for ever: the idle timeout only applied once the
/// handshake was over.
async fn stalled_handshakes_are_closed_and_free_their_slots(kind: &str) {
    const SLOTS: usize = 3;
    let (_dir, cert, port) = start_tls_server_with(kind, |config| {
        config.idle_timeout_secs = 1;
        config.max_connections = SLOTS;
    })
    .await;

    let mut stalled = Vec::new();
    for index in 0..SLOTS {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        if index == 0 {
            stream.write_all(PARTIAL_CLIENT_HELLO).await.unwrap();
        }
        stalled.push(stream);
    }
    for (index, stream) in stalled.iter_mut().enumerate() {
        assert_closed_by_server(stream, IO_TIMEOUT, &format!("{} server, stalled handshake {}", kind, index)).await;
    }

    // Every slot was taken by them; a real client gets one now.
    let mut clients = Vec::new();
    for _ in 0..SLOTS {
        let mut client = Client::connect(port, &cert).await;
        assert_eq!(client.command("PING").await, "PONG");
        clients.push(client);
    }
}

#[tokio::test]
async fn stalled_tls_handshakes_are_closed_and_free_their_slots() {
    stalled_handshakes_are_closed_and_free_their_slots("basic").await;
}

#[tokio::test]
async fn stalled_tls_handshakes_are_closed_and_free_their_slots_on_the_optimized_server() {
    stalled_handshakes_are_closed_and_free_their_slots("optimized").await;
}

/// With no idle timeout configured a handshake is still bounded, by
/// `TLS_HANDSHAKE_TIMEOUT`, and a handshake that completes in time is not
/// affected by the bound afterwards.
#[tokio::test]
async fn a_stalled_tls_handshake_is_closed_without_an_idle_timeout_too() {
    let limit = diskdb::config::TLS_HANDSHAKE_TIMEOUT;
    assert_eq!(diskdb::config::ConnectionLimits::default().tls_handshake_timeout(), limit);
    assert!(limit <= Duration::from_secs(15), "the test waits for the limit");

    for kind in ["basic", "optimized"] {
        let (_dir, cert, port) = start_tls_server_with(kind, |_| {}).await;
        let mut silent = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut partial = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        partial.write_all(PARTIAL_CLIENT_HELLO).await.unwrap();
        let mut client = Client::connect(port, &cert).await;

        // Not closed early: half the limit later both are still open.
        let mut byte = [0u8; 1];
        assert!(
            timeout(limit / 2, silent.read(&mut byte)).await.is_err(),
            "{} server: a silent connection was closed before the handshake limit",
            kind
        );
        assert_closed_by_server(&mut silent, limit, &format!("{} server, silent connection", kind)).await;
        assert_closed_by_server(&mut partial, limit, &format!("{} server, partial ClientHello", kind)).await;

        // The basic server has no idle timeout by default: a session that
        // was established stays open past the handshake limit.
        if kind == "basic" {
            assert_eq!(client.command("PING").await, "PONG");
        }
    }
}

/// A pipeline written in full before any reply is read completes over TLS
/// too (see `tests/pipeline_backlog_test.rs`): the server keeps reading
/// while its replies wait for room. The client is a blocking one on its own
/// thread, which does nothing but send until it has sent everything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tls_pipeline_written_in_full_before_reading_completes() {
    use std::io::{Read, Write};
    const COMMANDS: usize = 100_000;
    const STUCK: Duration = Duration::from_secs(60);

    for kind in ["basic", "optimized"] {
        let (_dir, cert, port) = start_tls_server_with(kind, |_| {}).await;
        let pem = std::fs::read(&cert.cert).unwrap();
        // A thread of its own, not the blocking pool: if the connection
        // is stuck the thread never ends (the TLS library retries a send
        // that timed out), and the runtime would wait for it.
        let (done, finished) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let connector = native_tls::TlsConnector::builder()
                .disable_built_in_roots(true)
                .add_root_certificate(native_tls::Certificate::from_pem(&pem).unwrap())
                .build()
                .unwrap();
            let tcp = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            tcp.set_write_timeout(Some(STUCK)).unwrap();
            tcp.set_read_timeout(Some(STUCK)).unwrap();
            let mut stream = connector.connect("localhost", tcp).unwrap();

            // A long key, so that the requests are far more than the socket
            // buffers hold, as the replies are.
            let key = "pipelined-".repeat(20);
            let value = "v".repeat(240);
            stream.write_all(format!("SET {} {}\n", key, value).as_bytes()).unwrap();
            let mut ok = [0u8; 3];
            stream.read_exact(&mut ok).unwrap();
            assert_eq!(&ok, b"OK\n");

            let requests = format!("GET {}\n", key).repeat(COMMANDS);
            stream
                .write_all(requests.as_bytes())
                .unwrap_or_else(|e| panic!("{} server: sending the pipeline got stuck: {}", kind, e));
            let mut replies = vec![0u8; COMMANDS * (value.len() + 1)];
            stream
                .read_exact(&mut replies)
                .unwrap_or_else(|e| panic!("{} server: reading the replies got stuck: {}", kind, e));
            assert!(replies == format!("{}\n", value).repeat(COMMANDS).into_bytes(), "{} server: wrong replies", kind);
            let _ = done.send(());
        });
        timeout(STUCK * 2, finished)
            .await
            .unwrap_or_else(|_| panic!("{} server: the pipeline got stuck", kind))
            .unwrap_or_else(|_| panic!("{} server: the pipelining client failed", kind));
    }
}

/// `MULTI`/`EXEC` and `WATCH` over TLS, on both servers, in both protocols.
#[tokio::test]
async fn transactions_work_over_tls() {
    for kind in ["basic", "optimized"] {
        let (_dir, cert, port) = start_tls_server_with(kind, |_| {}).await;
        let mut client = Client::connect(port, &cert).await;
        let mut other = Client::connect(port, &cert).await;

        // The line protocol, one request at a time.
        assert_eq!(client.command("MULTI").await, "OK", "{}", kind);
        assert_eq!(client.command("SET a 1").await, "QUEUED", "{}", kind);
        assert_eq!(client.command("INCR a").await, "QUEUED", "{}", kind);
        assert_eq!(other.command("GET a").await, "(nil)", "{}", kind);
        client.send("EXEC\n").await;
        assert_eq!(client.read_line().await, "OK", "{}", kind);
        assert_eq!(client.read_line().await, "2", "{}", kind);
        assert_eq!(other.command("GET a").await, "2", "{}", kind);

        // RESP, written at once, as a client's pipeline is.
        client
            .send("*1\r\n$5\r\nMULTI\r\n*2\r\n$4\r\nINCR\r\n$1\r\na\r\n*2\r\n$3\r\nGET\r\n$1\r\na\r\n*1\r\n$4\r\nEXEC\r\n")
            .await;
        for expected in ["+OK", "+QUEUED", "+QUEUED", "*2", ":3", "$1", "3"] {
            assert_eq!(client.read_line().await, expected, "{}", kind);
        }

        // A watched key written by another connection.
        assert_eq!(client.command("WATCH a").await, "OK", "{}", kind);
        assert_eq!(other.command("SET a 10").await, "OK", "{}", kind);
        assert_eq!(client.command("MULTI").await, "OK", "{}", kind);
        assert_eq!(client.command("INCR a").await, "QUEUED", "{}", kind);
        assert_eq!(client.command("EXEC").await, "(nil)", "{}", kind);
        assert_eq!(other.command("GET a").await, "10", "{}", kind);
    }
}

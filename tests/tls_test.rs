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
use tokio::time::{sleep, timeout};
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

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn tls_config(dir: &Path, cert: &TestCert, port: u16) -> Config {
    Config {
        server_port: port,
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

async fn wait_until_listening(port: u16) {
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return;
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!("server did not start listening on port {}", port);
}

/// Start the basic server with TLS on a free port.
async fn start_tls_server() -> (TempDir, TestCert, u16) {
    let dir = TempDir::new().unwrap();
    let cert = generate_cert(dir.path());
    let port = free_port();
    let config = tls_config(dir.path(), &cert, port);
    let server = Server::new(config.clone(), storage(&config)).unwrap();
    tokio::spawn(async move {
        let _ = server.start().await;
    });
    wait_until_listening(port).await;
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
    assert_eq!(client.command("SET greeting hello world").await, "OK");
    assert_eq!(client.command("GET greeting").await, "hello world");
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
    let port = free_port();
    let config = tls_config(dir.path(), &cert, port);
    let server = OptimizedServer::new(config.clone(), storage(&config)).unwrap();
    tokio::spawn(async move {
        let _ = server.start().await;
    });
    wait_until_listening(port).await;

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
    let base = tls_config(dir.path(), &cert, free_port());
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
    let base = tls_config(dir.path(), &cert, free_port());
    let storage = storage(&base);

    let missing = Config { cert_path: Some(dir.path().join("nope.pem")), ..base.clone() };
    assert!(Server::new(missing, storage.clone()).is_err(), "missing certificate file accepted");

    let garbage_path = dir.path().join("garbage.pem");
    std::fs::write(&garbage_path, "this is not a certificate").unwrap();
    let garbage = Config { cert_path: Some(garbage_path), ..base };
    assert!(Server::new(garbage, storage).is_err(), "invalid certificate accepted");

}

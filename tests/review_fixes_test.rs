//! Tests for the fixes an external review asked for:
//!
//! - `TCP_NODELAY` on every accepted TCP connection, plain and TLS;
//! - an HTTP request sent to the database port is not executed;
//! - a connection that does not authenticate in time is closed;
//! - how long `EXEC` holds the exclusive lock is reported;
//! - an address in use is reported with the address and the setting.

mod common;

use common::wire::{self, Client, Kind, Running, Value, KINDS};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

/// Long enough for a slow machine; only reached when something is wrong.
const DEADLINE: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// TLS helpers
// ---------------------------------------------------------------------------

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
        assert!(output.status.success(), "openssl {:?} failed: {}", args, String::from_utf8_lossy(&output.stderr));
    };
    run(&[
        "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "30",
        "-subj", "/CN=localhost",
        "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1",
        "-addext", "extendedKeyUsage=serverAuth",
        "-keyout", raw_key.to_str().unwrap(),
        "-out", cert.to_str().unwrap(),
    ]);
    run(&["pkcs8", "-topk8", "-nocrypt", "-in", raw_key.to_str().unwrap(), "-out", key.to_str().unwrap()]);
    TestCert { cert, key }
}

async fn tls_connect(addr: std::net::SocketAddr, cert: &TestCert) -> tokio_native_tls::TlsStream<TcpStream> {
    let pem = std::fs::read(&cert.cert).unwrap();
    let connector = native_tls::TlsConnector::builder()
        .disable_built_in_roots(true)
        .add_root_certificate(native_tls::Certificate::from_pem(&pem).unwrap())
        .build()
        .unwrap();
    let tcp = TcpStream::connect(addr).await.unwrap();
    timeout(DEADLINE, tokio_native_tls::TlsConnector::from(connector).connect("localhost", tcp))
        .await
        .expect("the TLS handshake did not finish")
        .expect("the TLS handshake failed")
}

/// A server of `kind` that speaks TLS, with a certificate made for it.
async fn start_tls(kind: Kind, password: Option<&str>, configure: impl FnOnce(&mut diskdb::Config)) -> (TempDir, TestCert, Running) {
    let dir = TempDir::new().unwrap();
    let cert = generate_cert(dir.path());
    let server = wire::start_with(kind, 2, password, |config| {
        config.use_tls = true;
        config.cert_path = Some(cert.cert.clone());
        config.key_path = Some(cert.key.clone());
        configure(config);
    })
    .await;
    (dir, cert, server)
}

// ---------------------------------------------------------------------------
// 1. TCP_NODELAY
// ---------------------------------------------------------------------------

/// Send `batches` batches of ten `PING`s, each batch in one write, and read
/// the ten replies of each before the next. Returns how long it took.
async fn ping_batches<S: AsyncRead + AsyncWrite + Unpin>(stream: S, batches: usize) -> Duration {
    let mut stream = BufReader::new(stream);
    let started = Instant::now();
    let mut line = String::new();
    for _ in 0..batches {
        stream.get_mut().write_all(&b"PING\n".repeat(10)).await.unwrap();
        stream.get_mut().flush().await.unwrap();
        for _ in 0..10 {
            line.clear();
            let read = timeout(DEADLINE, stream.read_line(&mut line)).await.expect("no reply to a PING").unwrap();
            assert!(read > 0, "the server closed the connection");
            assert_eq!(line, "PONG\n");
        }
    }
    started.elapsed()
}

/// Without `TCP_NODELAY` on the server's socket, every reply after the
/// first of a batch waits for the client's delayed ACK: about 40 ms a
/// batch on Linux, more than 2 s for 50 batches. With it the whole run
/// takes milliseconds.
///
/// A machine that stalls for a moment must not fail this, so the best of a
/// few runs counts. On some systems (the macOS loopback interface) the
/// stall does not show even without the option, which is why the option
/// itself is asserted in `accepted_tcp_sockets_have_nodelay_set`.
async fn assert_batches_are_fast<F, Fut, S>(what: &str, mut connect: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = S>,
    S: AsyncRead + AsyncWrite + Unpin,
{
    const LIMIT: Duration = Duration::from_secs(1);
    let mut best = Duration::MAX;
    for _ in 0..4 {
        best = best.min(ping_batches(connect().await, 50).await);
        if best < LIMIT {
            return;
        }
    }
    panic!("{}: 50 batches of 10 PINGs took {:?} at best; Nagle's algorithm is delaying the replies", what, best);
}

#[tokio::test]
async fn pipelined_batches_are_not_delayed_over_plain_tcp() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let addr = server.addr;
        // The client's socket keeps its defaults, as a client library's may.
        assert_batches_are_fast(&format!("{:?} over TCP", kind), || async move { TcpStream::connect(addr).await.unwrap() })
            .await;
        server.shut_down().await;
    }
}

#[tokio::test]
async fn pipelined_batches_are_not_delayed_over_tls() {
    for kind in KINDS {
        let (_dir, cert, server) = start_tls(kind, None, |_| {}).await;
        let addr = server.addr;
        let cert = &cert;
        assert_batches_are_fast(&format!("{:?} over TLS", kind), || async move { tls_connect(addr, cert).await }).await;
        server.shut_down().await;
    }
}

/// The option itself, read back from the socket the server accepted: every
/// TCP connection has it, on both servers, with and without TLS.
#[tokio::test]
async fn accepted_tcp_sockets_have_nodelay_set() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        for _ in 0..3 {
            server.connect().await;
        }
        assert_eq!(server.executor.metrics().tcp_nodelay_counts(), (3, 0), "{:?} over TCP", kind);
        server.shut_down().await;

        let (_dir, cert, server) = start_tls(kind, None, |_| {}).await;
        for _ in 0..2 {
            let mut stream = BufReader::new(tls_connect(server.addr, &cert).await);
            stream.get_mut().write_all(b"PING\n").await.unwrap();
            let mut line = String::new();
            timeout(DEADLINE, stream.read_line(&mut line)).await.expect("no reply over TLS").unwrap();
            assert_eq!(line, "PONG\n");
        }
        assert_eq!(server.executor.metrics().tcp_nodelay_counts(), (2, 0), "{:?} over TLS", kind);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// 2. HTTP requests are not executed
// ---------------------------------------------------------------------------

/// The body `curl --data-binary $'SET victim pwned\nBACKUP web\n'` sends.
const BODY: &str = "SET victim pwned\nBACKUP web\n";

/// The bytes curl sends for
/// `curl --http0.9 --data-binary $'SET victim pwned\nBACKUP web\n' http://127.0.0.1:<port>/`:
/// the request line and headers, a blank line, then the body.
fn curl_post(port: u16) -> (String, String) {
    let head = format!(
        "POST / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUser-Agent: curl/8.7.1\r\nAccept: */*\r\nContent-Length: {}\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n\r\n",
        port,
        BODY.len()
    );
    (head, BODY.to_string())
}

/// Send `pieces` one write at a time, pausing between them, and return
/// everything the server sends until it closes the connection.
async fn send_and_read_all(addr: std::net::SocketAddr, pieces: &[&[u8]]) -> Vec<u8> {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.set_nodelay(true).unwrap();
    for (index, piece) in pieces.iter().enumerate() {
        if index > 0 {
            sleep(Duration::from_millis(100)).await;
        }
        // The server may have closed already; what matters is what ran.
        if stream.write_all(piece).await.is_err() {
            break;
        }
    }
    let mut received = Vec::new();
    match timeout(DEADLINE, stream.read_to_end(&mut received)).await {
        Ok(_) => received,
        Err(_) => panic!("the server kept the connection of an HTTP request open; it sent {:?}", String::from_utf8_lossy(&received)),
    }
}

/// A server whose backups go to a directory the test can look into.
async fn start_for_http(kind: Kind, password: Option<&str>) -> (TempDir, Running) {
    let backups = TempDir::new().unwrap();
    let path = backups.path().join("backups");
    let server = wire::start_with(kind, 2, password, |config| config.backup_path = Some(path)).await;
    (backups, server)
}

async fn authenticated(server: &Running, password: Option<&str>) -> Client {
    let mut client = server.connect_silently().await;
    if let Some(password) = password {
        assert_eq!(client.call(&["AUTH", password]).await, wire::ok());
    }
    client
}

/// Nothing of the request ran: the key is not there and no backup exists.
async fn assert_nothing_ran(server: &Running, backups: &TempDir, password: Option<&str>, what: &str) {
    let mut client = authenticated(server, password).await;
    assert_eq!(client.call(&["EXISTS", "victim"]).await, Value::Int(0), "{}: the body of the request was executed", what);
    assert_eq!(client.call(&["DBSIZE"]).await, Value::Int(0), "{}: something was written", what);
    let dir = backups.path().join("backups");
    let entries: Vec<_> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries.map(|entry| entry.unwrap().file_name()).collect(),
        Err(_) => Vec::new(),
    };
    assert!(entries.is_empty(), "{}: a backup was created: {:?}", what, entries);
}

#[tokio::test]
async fn an_http_post_is_closed_and_its_body_is_not_executed() {
    for kind in KINDS {
        for password in [None, Some("sesame")] {
            let (backups, server) = start_for_http(kind, password).await;
            let (head, body) = curl_post(server.addr.port());
            let whole = format!("{}{}", head, body);
            let what = format!("{:?}, password {:?}", kind, password.is_some());

            // As curl sends it: everything in one write.
            let reply = send_and_read_all(server.addr, &[whole.as_bytes()]).await;
            assert!(reply.is_empty(), "{}: the server answered an HTTP request: {:?}", what, String::from_utf8_lossy(&reply));
            assert_nothing_ran(&server, &backups, password, &format!("{}, one write", what)).await;

            // Headers and body apart, as a browser may send them.
            let reply = send_and_read_all(server.addr, &[head.as_bytes(), body.as_bytes()]).await;
            assert!(reply.is_empty(), "{}: {:?}", what, String::from_utf8_lossy(&reply));
            assert_nothing_ran(&server, &backups, password, &format!("{}, two writes", what)).await;

            // Line by line, and the body a line at a time.
            let mut pieces: Vec<&[u8]> = head.split_inclusive('\n').map(str::as_bytes).collect();
            pieces.extend(body.split_inclusive('\n').map(str::as_bytes));
            let reply = send_and_read_all(server.addr, &pieces).await;
            assert!(reply.is_empty(), "{}: {:?}", what, String::from_utf8_lossy(&reply));
            assert_nothing_ran(&server, &backups, password, &format!("{}, many writes", what)).await;

            assert_eq!(server.executor.metrics().rejected_http_requests(), 3, "{}", what);
            server.shut_down().await;
        }
    }
}

#[tokio::test]
async fn other_http_requests_are_closed_too() {
    let requests: [&str; 9] = [
        "GET / HTTP/1.1\r\nHost: localhost\r\n\r\nSET victim pwned\n",
        "get /index.html http/1.0\r\n\r\nSET victim pwned\n",
        "PUT /x HTTP/1.1\r\nHost: localhost\r\nContent-Length: 17\r\n\r\nSET victim pwned\n",
        "DELETE /x HTTP/1.1\r\n\r\nSET victim pwned\n",
        "OPTIONS * HTTP/1.1\r\n\r\nSET victim pwned\n",
        "PATCH /x HTTP/1.1\r\n\r\nSET victim pwned\n",
        "HEAD / HTTP/1.1\r\n\r\nSET victim pwned\n",
        // A request line that would be a command, given away by its header.
        "SET /victim HTTP/1.1\r\nhost:localhost\r\nSET victim pwned\n",
        "Host: localhost\r\nSET victim pwned\n",
    ];
    for kind in KINDS {
        let (backups, server) = start_for_http(kind, None).await;
        for request in requests {
            let reply = send_and_read_all(server.addr, &[request.as_bytes()]).await;
            let mut client = server.connect().await;
            assert_eq!(client.call(&["EXISTS", "victim"]).await, Value::Int(0), "{:?}: {:?} ran its body", kind, request);
            // Only the one request that began with a valid command has
            // anything to be answered.
            if request.starts_with("SET /victim") {
                assert_eq!(reply, b"OK\n", "{:?}: {:?}", kind, request);
                assert_eq!(client.call(&["DEL", "/victim"]).await, Value::Int(1));
            } else {
                assert!(reply.is_empty(), "{:?}: {:?} was answered {:?}", kind, request, String::from_utf8_lossy(&reply));
            }
        }
        assert_nothing_ran(&server, &backups, None, &format!("{:?}", kind)).await;
        assert_eq!(server.executor.metrics().rejected_http_requests(), requests.len() as u64, "{:?}", kind);
        server.shut_down().await;
    }
}

/// What looks a little like HTTP and is not: the `GET` command, commands
/// whose names begin like a method, and the words as keys and values in
/// both protocols.
#[tokio::test]
async fn commands_that_resemble_http_still_work() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut client = server.connect().await;

        assert_eq!(client.line("SET key value").await, "OK");
        assert_eq!(client.line("GET key").await, "value");
        assert_eq!(client.line("get key").await, "value");
        // A key that looks like a path, and one named like a version.
        assert_eq!(client.line("SET /index.html page").await, "OK");
        assert_eq!(client.line("GET /index.html").await, "page");
        assert_eq!(client.line("SET HTTP/1.1 version").await, "OK");
        assert_eq!(client.line("GET HTTP/1.1").await, "version");
        // The words as arguments of a line.
        // (One word each: with the `c_parser` feature the `SET` and `ECHO`
        // of a line take no value with spaces in it.)
        assert_eq!(client.line("SET greeting POST").await, "OK");
        assert_eq!(client.line("GET greeting").await, "POST");
        assert_eq!(client.line("SET greeting HTTP/1.1").await, "OK");
        assert_eq!(client.line("GET greeting").await, "HTTP/1.1");
        assert_eq!(client.line("ECHO Host:").await, "Host:");
        assert_eq!(client.line("RPUSH methods POST PUT DELETE Host:").await, "4");
        assert_eq!(client.line("DEL methods").await, "1");
        // A `GET` with too many arguments that is not a request line is
        // answered as before, and the connection stays open.
        assert!(client.line("GET a b").await.starts_with("ERROR:"), "{:?}", kind);
        assert_eq!(client.line("PING").await, "PONG");

        // RESP is never looked at for this: any word may be a key, a
        // value, or a command name that does not exist.
        assert_eq!(client.call(&["SET", "POST", "Host: example"]).await, wire::ok());
        assert_eq!(client.call(&["GET", "POST"]).await, wire::bulk("Host: example"));
        assert_eq!(client.call(&["SET", "Host:", "/ HTTP/1.1"]).await, wire::ok());
        assert_eq!(client.call(&["GET", "Host:"]).await, wire::bulk("/ HTTP/1.1"));
        assert_eq!(client.call(&["POST", "/", "HTTP/1.1"]).await, Value::Error("ERR unknown command 'POST'".to_string()));
        assert_eq!(client.call(&["PING"]).await, Value::Simple("PONG".to_string()));

        assert_eq!(server.executor.metrics().rejected_http_requests(), 0, "{:?}", kind);
        server.shut_down().await;
    }
}

/// Requests that arrived before the HTTP line were complete requests of
/// their own and are answered; nothing after it is.
#[tokio::test]
async fn requests_ahead_of_an_http_line_are_answered_and_none_after_it() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let reply = send_and_read_all(server.addr, &[b"SET before 1\nPOST / HTTP/1.1\nSET after 2\n"]).await;
        assert_eq!(reply, b"OK\n", "{:?}", kind);
        let mut client = server.connect().await;
        assert_eq!(client.call(&["EXISTS", "before", "after"]).await, Value::Int(1), "{:?}", kind);
        assert_eq!(client.call(&["GET", "after"]).await, Value::Nil, "{:?}", kind);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// 3. The authentication deadline
// ---------------------------------------------------------------------------

/// True once the server has closed `stream`: a read returns the end of the
/// stream or an error. False if nothing happened within `wait`.
async fn closed_within<S: AsyncRead + Unpin>(stream: &mut S, wait: Duration) -> bool {
    let mut buffer = [0u8; 256];
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, stream.read(&mut buffer)).await {
            Err(_) => return false,
            Ok(Ok(0)) | Ok(Err(_)) => return true,
            // A reply to something sent earlier; keep reading.
            Ok(Ok(_)) => {}
        }
    }
}

/// Connect, authenticate and `PING`. `None` if the server closed the
/// connection instead, as it does at the connection limit.
async fn try_authenticated_ping(addr: std::net::SocketAddr, password: &str) -> Option<()> {
    let stream = TcpStream::connect(addr).await.ok()?;
    let mut stream = BufReader::new(stream);
    stream.get_mut().write_all(format!("AUTH {}\nPING\n", password).as_bytes()).await.ok()?;
    let mut line = String::new();
    for expected in ["OK\n", "PONG\n"] {
        line.clear();
        match timeout(DEADLINE, stream.read_line(&mut line)).await {
            Ok(Ok(read)) if read > 0 && line == expected => {}
            _ => return None,
        }
    }
    Some(())
}

#[tokio::test]
async fn unauthenticated_connections_give_their_slots_back_after_the_deadline() {
    const SLOTS: usize = 4;
    for kind in KINDS {
        let server = wire::start_with(kind, 2, Some("sesame"), |config| {
            config.max_connections = SLOTS + 1;
            config.auth_timeout_secs = 1;
        })
        .await;

        // One client that authenticates and then stays idle for longer
        // than the deadline.
        let mut idle = server.connect_silently().await;
        assert_eq!(idle.call(&["AUTH", "sesame"]).await, wire::ok());

        // Every other slot is taken by a connection that never
        // authenticates. One of them keeps sending commands that are
        // refused, which must not buy it time.
        let mut holders = Vec::new();
        for _ in 0..SLOTS {
            holders.push(TcpStream::connect(server.addr).await.unwrap());
        }
        // The server has accepted them all once the last is being served.
        let mut line = String::new();
        let mut probe = BufReader::new(holders.pop().unwrap());
        probe.get_mut().write_all(b"PING\n").await.unwrap();
        timeout(DEADLINE, probe.read_line(&mut line)).await.expect("no reply").unwrap();
        assert_eq!(line, "ERROR: NOAUTH Authentication required.\n", "{:?}", kind);
        let mut busy = probe.into_inner();

        // With every slot held, a client that has the password is turned
        // away. (Unless the deadline has passed already on a slow machine,
        // in which case there is nothing to see here.)
        let started = Instant::now();
        let refused = try_authenticated_ping(server.addr, "sesame").await.is_none();
        if started.elapsed() < Duration::from_millis(500) {
            assert!(refused, "{:?}: a client got in although every slot was held", kind);
        }

        // Keep the busy connection busy until it is closed.
        let chatter = tokio::spawn(async move {
            let started = Instant::now();
            while started.elapsed() < DEADLINE {
                if busy.write_all(b"GET key\n").await.is_err() {
                    break;
                }
                if closed_within(&mut busy, Duration::from_millis(100)).await {
                    return true;
                }
            }
            false
        });

        // Once the deadline passes the slots are free again.
        let started = Instant::now();
        loop {
            if try_authenticated_ping(server.addr, "sesame").await.is_some() {
                break;
            }
            assert!(started.elapsed() < DEADLINE, "{:?}: no slot was given back after the authentication deadline", kind);
            sleep(Duration::from_millis(100)).await;
        }
        for holder in &mut holders {
            assert!(closed_within(holder, DEADLINE).await, "{:?}: an unauthenticated connection stayed open", kind);
        }
        assert!(chatter.await.unwrap(), "{:?}: refused commands kept an unauthenticated connection open", kind);
        assert_eq!(server.executor.metrics().auth_timeouts(), SLOTS as u64, "{:?}", kind);

        // The authenticated connection was idle through all of it, well
        // past the deadline, and is still served.
        sleep(Duration::from_millis(1500)).await;
        assert_eq!(idle.call(&["PING"]).await, Value::Simple("PONG".to_string()), "{:?}", kind);
        let info = idle.call(&["INFO", "clients"]).await.text();
        assert!(info.contains(&format!("auth_timeout_connections:{}\r\n", SLOTS)), "{:?}: {}", kind, info);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn without_a_password_there_is_no_authentication_deadline() {
    for kind in KINDS {
        let server = wire::start_with(kind, 2, None, |config| config.auth_timeout_secs = 1).await;
        let mut silent = TcpStream::connect(server.addr).await.unwrap();
        assert!(!closed_within(&mut silent, Duration::from_millis(2500)).await, "{:?}: an idle connection was closed", kind);
        silent.write_all(b"PING\n").await.unwrap();
        let mut reply = [0u8; 5];
        timeout(DEADLINE, silent.read_exact(&mut reply)).await.expect("no reply").unwrap();
        assert_eq!(&reply, b"PONG\n");
        assert_eq!(server.executor.metrics().auth_timeouts(), 0);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_deadline_of_zero_means_none() {
    for kind in KINDS {
        let server = wire::start_with(kind, 2, Some("sesame"), |config| config.auth_timeout_secs = 0).await;
        let mut silent = TcpStream::connect(server.addr).await.unwrap();
        assert!(!closed_within(&mut silent, Duration::from_millis(2500)).await, "{:?}", kind);
        silent.write_all(b"AUTH sesame\n").await.unwrap();
        let mut reply = [0u8; 3];
        timeout(DEADLINE, silent.read_exact(&mut reply)).await.expect("no reply").unwrap();
        assert_eq!(&reply, b"OK\n");
        server.shut_down().await;
    }
}

/// Over TLS the deadline covers the handshake and what follows it: a peer
/// that never starts the handshake, and one that completes it and then
/// says nothing, are both closed; one that authenticates stays.
#[tokio::test]
async fn the_deadline_applies_to_tls_connections() {
    for kind in KINDS {
        let (_dir, cert, server) = start_tls(kind, Some("sesame"), |config| config.auth_timeout_secs = 1).await;

        let mut no_handshake = TcpStream::connect(server.addr).await.unwrap();
        let mut silent = tls_connect(server.addr, &cert).await;
        let mut authenticated = BufReader::new(tls_connect(server.addr, &cert).await);
        authenticated.get_mut().write_all(b"AUTH sesame\n").await.unwrap();
        let mut line = String::new();
        timeout(DEADLINE, authenticated.read_line(&mut line)).await.expect("no reply").unwrap();
        assert_eq!(line, "OK\n");

        assert!(closed_within(&mut no_handshake, DEADLINE).await, "{:?}: no handshake, and not closed", kind);
        assert!(closed_within(&mut silent, DEADLINE).await, "{:?}: no AUTH after the handshake, and not closed", kind);

        sleep(Duration::from_millis(1500)).await;
        authenticated.get_mut().write_all(b"PING\n").await.unwrap();
        line.clear();
        timeout(DEADLINE, authenticated.read_line(&mut line)).await.expect("no reply").unwrap();
        assert_eq!(line, "PONG\n", "{:?}", kind);
        server.shut_down().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_deadline_applies_to_the_unix_socket() {
    for kind in KINDS {
        // A short path: socket paths are limited to about 100 bytes.
        let dir = tempfile::Builder::new().prefix("dk").tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("s.sock");
        let path = socket.clone();
        let server = wire::start_with(kind, 2, Some("sesame"), move |config| {
            config.unix_socket_path = Some(path);
            config.auth_timeout_secs = 1;
        })
        .await;

        let mut silent = tokio::net::UnixStream::connect(&socket).await.unwrap();
        let mut authenticated = BufReader::new(tokio::net::UnixStream::connect(&socket).await.unwrap());
        authenticated.get_mut().write_all(b"AUTH sesame\n").await.unwrap();
        let mut line = String::new();
        timeout(DEADLINE, authenticated.read_line(&mut line)).await.expect("no reply").unwrap();
        assert_eq!(line, "OK\n");

        assert!(closed_within(&mut silent, DEADLINE).await, "{:?}: an unauthenticated Unix connection stayed open", kind);
        sleep(Duration::from_millis(1500)).await;
        authenticated.get_mut().write_all(b"PING\n").await.unwrap();
        line.clear();
        timeout(DEADLINE, authenticated.read_line(&mut line)).await.expect("no reply").unwrap();
        assert_eq!(line, "PONG\n", "{:?}", kind);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// 4. How long EXEC holds the exclusive lock
// ---------------------------------------------------------------------------

fn info_value(info: &str, name: &str) -> u64 {
    info.lines()
        .find_map(|line| line.strip_prefix(&format!("{}:", name)))
        .unwrap_or_else(|| panic!("no {} in {}", name, info))
        .trim()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn exec_lock_holds_are_counted_in_info_and_in_the_metrics() {
    for kind in KINDS {
        // A threshold of 1 ms, which a transaction of many thousands of
        // writes takes on any machine.
        let server = wire::start_with(kind, 2, None, |config| {
            config.slowlog_ms = 1;
            config.metrics_port = Some(0);
        })
        .await;
        let mut client = server.connect().await;

        let info = client.call(&["INFO", "transactions"]).await.text();
        for field in ["exec_lock_holds", "exec_lock_hold_usec_total", "exec_lock_hold_usec_max", "exec_lock_holds_slow"] {
            assert_eq!(info_value(&info, field), 0, "{:?}: {}", kind, field);
        }

        // A small transaction, and one that a WATCH stops: both took the
        // lock.
        assert_eq!(client.call(&["MULTI"]).await, wire::ok());
        client.call(&["SET", "a", "1"]).await;
        assert_eq!(client.call(&["EXEC"]).await.items().len(), 1);
        assert_eq!(client.call(&["WATCH", "a"]).await, wire::ok());
        let mut other = server.connect().await;
        assert_eq!(other.call(&["SET", "a", "2"]).await, wire::ok());
        assert_eq!(client.call(&["MULTI"]).await, wire::ok());
        client.call(&["GET", "a"]).await;
        assert_eq!(client.call(&["EXEC"]).await, Value::NilArray);

        let stats = server.executor.metrics().transaction_stats();
        assert_eq!(stats.lock_holds, 2, "{:?}", kind);
        assert!(stats.lock_hold_usec >= stats.lock_hold_max_usec, "{:?}: {:?}", kind, stats);

        // A long one: 20,000 pushes and a read of all of them.
        let mut request = Vec::new();
        request.extend_from_slice(&wire::resp(&["MULTI"]));
        for index in 0..20_000 {
            request.extend_from_slice(&wire::resp(&["RPUSH", "list", &format!("item-{}", index)]));
        }
        request.extend_from_slice(&wire::resp(&["LRANGE", "list", "0", "-1"]));
        request.extend_from_slice(&wire::resp(&["EXEC"]));
        client.send(&request).await;
        for _ in 0..20_002 {
            client.read().await.expect("the server closed the connection");
        }
        assert_eq!(client.read().await.expect("no reply to EXEC").items().len(), 20_001);

        let stats = server.executor.metrics().transaction_stats();
        assert_eq!(stats.lock_holds, 3, "{:?}", kind);
        assert!(stats.lock_hold_max_usec >= 1000, "{:?}: 20,000 commands in under a millisecond? {:?}", kind, stats);
        assert_eq!(stats.lock_holds_slow, 1, "{:?}: {:?}", kind, stats);

        let info = client.call(&["INFO", "transactions"]).await.text();
        assert_eq!(info_value(&info, "exec_lock_holds"), 3, "{:?}", kind);
        assert_eq!(info_value(&info, "exec_lock_holds_slow"), 1, "{:?}", kind);
        assert_eq!(info_value(&info, "exec_lock_hold_usec_max"), stats.lock_hold_max_usec, "{:?}", kind);
        assert_eq!(info_value(&info, "exec_lock_hold_usec_total"), stats.lock_hold_usec, "{:?}", kind);

        // The same numbers on the metrics endpoint.
        let mut http = TcpStream::connect(server.metrics_addr.unwrap()).await.unwrap();
        http.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        let mut body = String::new();
        timeout(DEADLINE, http.read_to_string(&mut body)).await.expect("no metrics").unwrap();
        assert!(body.contains("\ndiskdb_exec_lock_holds_total 3\n"), "{:?}: {}", kind, body);
        assert!(body.contains("\ndiskdb_exec_lock_holds_slow_total 1\n"), "{:?}: {}", kind, body);
        assert!(body.contains("\ndiskdb_exec_lock_hold_seconds_total 0."), "{:?}: {}", kind, body);
        assert!(body.contains("\ndiskdb_exec_lock_hold_max_seconds 0."), "{:?}: {}", kind, body);
        assert!(body.contains("\ndiskdb_auth_timeout_connections_total 0\n"), "{:?}: {}", kind, body);
        assert!(body.contains("\ndiskdb_rejected_http_requests_total 0\n"), "{:?}: {}", kind, body);
        server.shut_down().await;
    }
}

/// With the slow log off nothing is counted as slow.
#[tokio::test]
async fn no_lock_hold_is_slow_while_the_slow_log_is_off() {
    let server = wire::start_with(Kind::Basic, 2, None, |config| config.slowlog_ms = 0).await;
    let mut client = server.connect().await;
    let mut request = wire::resp(&["MULTI"]);
    for index in 0..5_000 {
        request.extend_from_slice(&wire::resp(&["RPUSH", "list", &format!("item-{}", index)]));
    }
    request.extend_from_slice(&wire::resp(&["EXEC"]));
    client.send(&request).await;
    for _ in 0..5_002 {
        client.read().await.expect("the server closed the connection");
    }
    let stats = server.executor.metrics().transaction_stats();
    assert_eq!((stats.lock_holds, stats.lock_holds_slow), (1, 0), "{:?}", stats);
    server.shut_down().await;
}

/// The default bound on a transaction: 65,536 commands.
#[tokio::test]
async fn the_default_transaction_limit_is_65536_commands() {
    assert_eq!(diskdb::Config::default().max_transaction_commands, 65_536);
    assert_eq!(diskdb::config::ConnectionLimits::default().max_transaction_commands, 65_536);

    let server = wire::start(Kind::Optimized, 2).await;
    let mut client = server.connect().await;
    let mut request = wire::resp(&["MULTI"]);
    for _ in 0..65_537 {
        request.extend_from_slice(&wire::resp(&["INCR", "n"]));
    }
    request.extend_from_slice(&wire::resp(&["EXEC"]));
    client.send(&request).await;
    assert_eq!(client.read().await.unwrap(), wire::ok());
    for index in 0..65_536 {
        assert_eq!(client.read().await.unwrap(), Value::Simple("QUEUED".to_string()), "command {}", index);
    }
    let refused = client.read().await.unwrap();
    assert!(refused.error().contains("at most 65536 commands (DISKDB_MAX_TRANSACTION_COMMANDS)"), "{:?}", refused);
    assert!(client.read().await.unwrap().error().starts_with("EXECABORT"));
    assert_eq!(client.call(&["GET", "n"]).await, Value::Nil);
    server.shut_down().await;
}

// ---------------------------------------------------------------------------
// 7. An address that is in use
// ---------------------------------------------------------------------------

/// The server binary with only the given `DISKDB_*` settings.
fn server_binary(database: &Path, settings: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("DISKDB_") {
            command.env_remove(name);
        }
    }
    command.env("DISKDB_PATH", database).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (name, value) in settings {
        command.env(name, value);
    }
    command
}

struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_second_server_on_the_same_port_says_which_port_and_how_to_change_it() {
    let dir = TempDir::new().unwrap();
    let mut first = KillOnDrop(server_binary(&dir.path().join("db1"), &[("DISKDB_PORT", "0")]).spawn().unwrap());
    let port = common::wait_for_tcp_port(&mut first.0, DEADLINE);

    let second = server_binary(&dir.path().join("db2"), &[("DISKDB_PORT", &port.to_string())]).output().unwrap();
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert_eq!(second.status.code(), Some(1), "stderr: {}", stderr);
    assert!(second.stdout.is_empty(), "the second server announced a listener: {:?}", String::from_utf8_lossy(&second.stdout));
    let expected = format!("diskdb: cannot listen: address 127.0.0.1:{} is already in use", port);
    assert!(stderr.contains(&expected), "stderr: {}", stderr);
    assert!(stderr.contains(&format!("listening on port {}", port)), "stderr: {}", stderr);
    assert!(stderr.contains("DISKDB_PORT"), "stderr: {}", stderr);
    // The bare operating-system text was all there was before.
    assert!(!stderr.contains("IO error: Address already in use"), "stderr: {}", stderr);

    // The first server is unharmed.
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    use std::io::{Read, Write};
    stream.write_all(b"PING\n").unwrap();
    let mut reply = [0u8; 5];
    stream.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"PONG\n");
}

#[tokio::test]
async fn both_servers_report_a_port_in_use_with_the_address_and_the_setting() {
    let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = holder.local_addr().unwrap().port();
    // The optimized server sets SO_REUSEPORT, with which a second listener
    // may share a port on some systems; a port that is merely held
    // without it is refused everywhere.
    for kind in KINDS {
        let dir = TempDir::new().unwrap();
        let config = diskdb::Config { server_port: port, database_path: dir.path().join("db"), ..diskdb::Config::default() };
        let storage = std::sync::Arc::new(diskdb::storage::rocksdb_storage::RocksDBStorage::new(&config.database_path).unwrap());
        let error = match kind {
            Kind::Basic => diskdb::Server::new(config, storage).unwrap().bind().await.err(),
            Kind::Optimized => diskdb::OptimizedServer::new(config, storage).unwrap().bind().await.err(),
        };
        let error = error.unwrap_or_else(|| panic!("{:?}: bound a port that is in use", kind));
        assert!(matches!(&error, diskdb::DiskDBError::Io(io) if io.kind() == std::io::ErrorKind::AddrInUse), "{:?}: {:?}", kind, error);
        let text = error.to_string();
        assert!(text.contains(&format!("address 127.0.0.1:{} is already in use", port)), "{:?}: {}", kind, text);
        assert!(text.contains("DISKDB_PORT") && text.contains("DISKDB_BIND"), "{:?}: {}", kind, text);
    }
}

#[cfg(unix)]
#[test]
fn a_second_server_on_the_same_unix_socket_names_the_path_and_the_setting() {
    let dir = tempfile::Builder::new().prefix("dk").tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("s.sock");
    let settings = [("DISKDB_UNIX_SOCKET", socket.to_str().unwrap()), ("DISKDB_TCP", "off")];
    let mut first = KillOnDrop(server_binary(&dir.path().join("db1"), &settings).spawn().unwrap());
    common::wait_for_listeners(&mut first.0, 1, DEADLINE);

    let second = server_binary(&dir.path().join("db2"), &settings).output().unwrap();
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert_eq!(second.status.code(), Some(1), "stderr: {}", stderr);
    let expected = format!("diskdb: cannot listen: Unix socket {} is already in use", socket.display());
    assert!(stderr.contains(&expected), "stderr: {}", stderr);
    assert!(stderr.contains("DISKDB_UNIX_SOCKET"), "stderr: {}", stderr);
    assert!(socket.exists(), "the socket of the first server was removed");
}

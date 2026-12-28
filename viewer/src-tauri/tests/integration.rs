//! Integration tests against real servers.
//!
//! They start a DiskDB server binary on a free port with a temporary data
//! directory and drive the same `Session` methods the Tauri commands call.
//! The binary is taken from `DISKDB_SERVER_BIN`, or from the repository's
//! `target/release/diskdb` or `target/debug/diskdb`; when none exists the
//! tests print a note and pass without running.
//!
//! The scan tests need a server that has `SCAN`: DiskDB after 3.0.0. Against
//! 3.0.0 they check that the viewer says it cannot list keys. They also run
//! against a private `redis-server` (from `VIEWER_TEST_REDIS_BIN` or the
//! PATH) when one is installed.

use diskdb_viewer::blob::Blob;
use diskdb_viewer::client::{Connection, Endpoint, Timeouts};
use diskdb_viewer::error::ErrorKind;
use diskdb_viewer::resp::Value;
use diskdb_viewer::session::Session;
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

// ---- harness ----------------------------------------------------------------

fn server_bin() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("DISKDB_SERVER_BIN") {
        if !p.is_empty() {
            let p = PathBuf::from(p);
            return p.exists().then_some(p);
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    ["target/release/diskdb", "target/debug/diskdb"]
        .iter()
        .map(|p| root.join(p))
        .find(|p| p.exists())
}

fn redis_bin() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("VIEWER_TEST_REDIS_BIN") {
        if !p.is_empty() {
            let p = PathBuf::from(p);
            return p.exists().then_some(p);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join("redis-server")).find(|p| p.exists())
}

fn temp_dir(tag: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    // Short, because Unix socket paths are limited to about 100 bytes.
    let d = std::env::temp_dir().join(format!(
        "ddv-{}-{}-{}",
        tag,
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct Server {
    child: Child,
    port: u16,
    dir: PathBuf,
    keep_dir: bool,
}

impl Server {
    fn endpoint(&self) -> Endpoint {
        Endpoint { host: "127.0.0.1".into(), port: self.port, socket: None, tls: false, ca_file: None }
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
        if !self.keep_dir {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// Starts DiskDB with extra environment variables. `port` 0 lets the
/// operating system choose; the port is read from the server's own
/// "listening tcp" line.
fn start_diskdb_in(bin: &Path, dir: PathBuf, port: u16, env: &[(&str, &str)]) -> Server {
    let mut last_error = String::new();
    // A fixed port can still be closing down when a server is restarted on
    // it, so starting is tried a few times.
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(300));
        }
        let err_path = dir.join(format!("stderr-{attempt}.log"));
        let mut cmd = Command::new(bin);
        cmd.env_clear()
            .env("DISKDB_PORT", port.to_string())
            .env("DISKDB_PATH", dir.join("db"))
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&err_path).expect("stderr file"));
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("start diskdb");
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut found = None;
        let mut line = String::new();
        for _ in 0..50 {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            if let Some(addr) = line.trim().strip_prefix("listening tcp ") {
                found = addr.rsplit(':').next().and_then(|p| p.parse::<u16>().ok());
                break;
            }
        }
        match found {
            Some(port) => {
                // Keep draining stdout so the server never blocks on a full pipe.
                std::thread::spawn(move || {
                    let mut sink = String::new();
                    while reader.read_line(&mut sink).unwrap_or(0) > 0 {
                        sink.clear();
                    }
                });
                return Server { child, port, dir, keep_dir: false };
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                last_error = std::fs::read_to_string(&err_path).unwrap_or_default();
                eprintln!("NOTE: server start attempt {attempt} failed: {}", last_error.trim());
            }
        }
    }
    panic!("the server did not report its TCP port; its stderr was:\n{last_error}");
}

fn start_diskdb(tag: &str, env: &[(&str, &str)]) -> Option<Server> {
    let Some(bin) = server_bin() else {
        eprintln!("SKIPPED: no DiskDB server binary (set DISKDB_SERVER_BIN)");
        return None;
    };
    Some(start_diskdb_in(&bin, temp_dir(tag), 0, env))
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn start_redis(tag: &str) -> Option<Server> {
    let bin = redis_bin()?;
    let dir = temp_dir(tag);
    let port = free_port();
    let child = Command::new(bin)
        .args(["--port", &port.to_string(), "--bind", "127.0.0.1", "--save", "", "--appendonly", "no"])
        .arg("--dir")
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let server = Server { child, port, dir, keep_dir: false };
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Some(server);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!("SKIPPED: redis-server did not start");
    None
}

fn timeouts() -> Timeouts {
    Timeouts { connect: Duration::from_secs(5), command: Duration::from_secs(20) }
}

fn quick() -> Timeouts {
    Timeouts { connect: Duration::from_millis(700), command: Duration::from_millis(700) }
}

fn c(parts: &[&str]) -> Vec<Vec<u8>> {
    parts.iter().map(|p| p.as_bytes().to_vec()).collect()
}

fn key(name: &str) -> Blob {
    Blob::full(name.as_bytes())
}

fn text(b: &Blob) -> &str {
    b.text.as_deref().expect("text blob")
}

/// A raw connection for seeding: the session's policy would refuse most of
/// these writes, which is the point of the policy.
async fn raw(endpoint: &Endpoint, password: Option<&str>) -> Connection {
    Connection::connect(endpoint, password, timeouts()).await.expect("raw connection")
}

async fn seed(conn: &mut Connection, commands: Vec<Vec<Vec<u8>>>) {
    for chunk in commands.chunks(2000) {
        let replies = conn.request(chunk).await.expect("seed");
        for (cmd, r) in chunk.iter().zip(&replies) {
            if let Value::Error(e) = r {
                panic!("seed command {:?} failed: {e}", String::from_utf8_lossy(&cmd[0]));
            }
        }
    }
}

async fn session(endpoint: &Endpoint) -> Session {
    Session::connect(endpoint.clone(), None, timeouts()).await.expect("session")
}

// ---- connecting -------------------------------------------------------------

#[tokio::test]
async fn connects_over_tcp_and_reports_status() {
    let Some(server) = start_diskdb("tcp", &[]) else { return };
    let mut s = session(&server.endpoint()).await;
    let st = s.status().await.unwrap();
    assert_eq!(st.server, "DiskDB");
    assert!(st.version.chars().next().unwrap().is_ascii_digit(), "{}", st.version);
    assert_eq!(st.endpoint, format!("127.0.0.1:{}", server.port));
    assert!(st.memory_bytes.unwrap() > 0);
    assert!(st.clients.unwrap() >= 1);
    assert!(st.ops_per_sec.is_some());
    assert!(!st.editing);
    assert_eq!(st.reconnects, 0);
    assert_eq!(s.total_keys().await.unwrap(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn connects_over_a_unix_socket() {
    let dir = temp_dir("unix");
    let sock = dir.join("s.sock");
    let Some(bin) = server_bin() else {
        eprintln!("SKIPPED: no DiskDB server binary (set DISKDB_SERVER_BIN)");
        return;
    };
    let _server = start_diskdb_in(&bin, dir.clone(), 0, &[("DISKDB_UNIX_SOCKET", sock.to_str().unwrap())]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ep = Endpoint {
        host: String::new(),
        port: 0,
        socket: Some(sock.to_str().unwrap().to_string()),
        tls: false,
        ca_file: None,
    };
    let mut s = session(&ep).await;
    assert!(s.status().await.unwrap().endpoint.starts_with("unix:"));

    let missing = Endpoint { socket: Some(dir.join("nope.sock").to_str().unwrap().into()), ..ep };
    let e = Session::connect(missing, None, quick()).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::Refused, "{e}");
    assert!(e.message.contains("No socket file"), "{e}");
}

fn openssl(args: &[&str]) -> bool {
    Command::new("openssl").args(args).output().map(|o| o.status.success()).unwrap_or(false)
}

#[tokio::test]
async fn connects_over_tls_and_reports_tls_failures() {
    let Some(bin) = server_bin() else {
        eprintln!("SKIPPED: no DiskDB server binary (set DISKDB_SERVER_BIN)");
        return;
    };
    let dir = temp_dir("tls");
    let (cert, raw_key, pkey) = (dir.join("cert.pem"), dir.join("key.raw.pem"), dir.join("key.pem"));
    let made = openssl(&[
        "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "30", "-subj", "/CN=localhost",
        "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1",
        "-addext", "extendedKeyUsage=serverAuth",
        "-keyout", raw_key.to_str().unwrap(), "-out", cert.to_str().unwrap(),
    ]) && openssl(&["pkcs8", "-topk8", "-nocrypt", "-in", raw_key.to_str().unwrap(), "-out", pkey.to_str().unwrap()]);
    if !made {
        eprintln!("SKIPPED: the openssl command-line tool is needed to make a test certificate");
        return;
    }
    let server = start_diskdb_in(
        &bin,
        dir.clone(),
        0,
        &[
            ("DISKDB_USE_TLS", "true"),
            ("DISKDB_CERT_PATH", cert.to_str().unwrap()),
            ("DISKDB_KEY_PATH", pkey.to_str().unwrap()),
        ],
    );
    let good = Endpoint {
        host: "localhost".into(),
        port: server.port,
        socket: None,
        tls: true,
        ca_file: Some(cert.to_str().unwrap().into()),
    };
    let mut s = Session::connect(good.clone(), None, timeouts()).await.expect("TLS with the CA file");
    assert_eq!(s.status().await.unwrap().server, "DiskDB");

    // By IP address: the certificate names 127.0.0.1 too.
    let by_ip = Endpoint { host: "127.0.0.1".into(), ..good.clone() };
    Session::connect(by_ip, None, timeouts()).await.expect("TLS by IP");

    // A different certificate in the CA file does not make this server
    // trusted.
    let (other, other_key) = (dir.join("other.pem"), dir.join("other.key.pem"));
    assert!(openssl(&[
        "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "30", "-subj", "/CN=localhost",
        "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1",
        "-keyout", other_key.to_str().unwrap(), "-out", other.to_str().unwrap(),
    ]));
    let foreign = Endpoint { ca_file: Some(other.to_str().unwrap().into()), ..good.clone() };
    let e = Session::connect(foreign, None, timeouts()).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::Tls, "{e}");

    // Without the CA file the self-signed certificate is not trusted.
    let untrusted = Endpoint { ca_file: None, ..good.clone() };
    let e = Session::connect(untrusted, None, timeouts()).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::Tls, "{e}");

    // A CA file that does not exist, and one that holds no certificate.
    let no_file = Endpoint { ca_file: Some(dir.join("missing.pem").to_str().unwrap().into()), ..good.clone() };
    assert_eq!(Session::connect(no_file, None, timeouts()).await.err().unwrap().kind, ErrorKind::Tls);
    let empty = dir.join("empty.pem");
    std::fs::write(&empty, "not a certificate\n").unwrap();
    let bad_file = Endpoint { ca_file: Some(empty.to_str().unwrap().into()), ..good.clone() };
    assert_eq!(Session::connect(bad_file, None, timeouts()).await.err().unwrap().kind, ErrorKind::Tls);

    // Plain text to a TLS server fails with an error, not a hang.
    let plain = Endpoint { tls: false, ca_file: None, ..good.clone() };
    let e = Session::connect(plain, None, quick()).await.err().unwrap();
    assert!(e.is_connection_loss(), "{e:?}");
    assert!(e.message.contains("turn TLS on"), "{e}");
    drop(server);

    // TLS to a plain-text server is a TLS failure.
    let Some(plain_server) = start_diskdb("tls-plain", &[]) else { return };
    let tls_to_plain = Endpoint { port: plain_server.port, ..good };
    let e = Session::connect(tls_to_plain, None, quick()).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::Tls, "{e}");
}

#[tokio::test]
async fn password_is_required_checked_and_accepted() {
    let Some(server) = start_diskdb("auth", &[("DISKDB_PASSWORD", "correct-horse")]) else { return };
    let ep = server.endpoint();
    let e = Session::connect(ep.clone(), None, timeouts()).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::AuthRequired, "{e}");
    let e = Session::connect(ep.clone(), Some(String::new()), timeouts()).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::AuthRequired, "{e}");
    let e = Session::connect(ep.clone(), Some("wrong".into()), timeouts()).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::AuthFailed, "{e}");
    assert!(!e.message.contains("wrong"), "the password must not be echoed: {e}");
    let mut s = Session::connect(ep.clone(), Some("correct-horse".into()), timeouts()).await.unwrap();
    assert_eq!(s.status().await.unwrap().server, "DiskDB");

    // The password is used again when the connection has to be re-opened.
    s.drop_connection();
    let st = s.status().await.unwrap();
    assert_eq!(st.reconnects, 1);

    // A password given to a server that has none is reported clearly.
    let Some(open) = start_diskdb("noauth", &[]) else { return };
    let e = Session::connect(open.endpoint(), Some("pw".into()), timeouts()).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::AuthFailed, "{e}");
    assert!(e.message.contains("leave the field empty"), "{e}");
}

#[tokio::test]
async fn refused_timeout_and_malformed_replies_are_told_apart() {
    // Nothing listens on a port that was just free. Another test running at
    // the same time may start its server on that very port in between, so a
    // different outcome is tried again on another port before it counts.
    let mut last = None;
    for _ in 0..5 {
        let ep = Endpoint { host: "127.0.0.1".into(), port: free_port(), socket: None, tls: false, ca_file: None };
        last = Some(Session::connect(ep, None, quick()).await.map(|_| ()).map_err(|e| (e.kind, e.to_string())));
        if matches!(last, Some(Err((ErrorKind::Refused, _)))) {
            break;
        }
    }
    assert!(matches!(last, Some(Err((ErrorKind::Refused, _)))), "{last:?}");

    // A host name that does not resolve.
    let ep = Endpoint { host: "no-such-host.invalid".into(), port: 6380, socket: None, tls: false, ca_file: None };
    let e = Session::connect(ep, None, quick()).await.err().unwrap();
    assert!(matches!(e.kind, ErrorKind::NotFound | ErrorKind::Refused | ErrorKind::Timeout), "{e:?}");

    // A listener that accepts and never answers.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    let hold = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = silent.accept().await {
            held.push(s);
        }
    });
    let ep = Endpoint { host: "127.0.0.1".into(), port, socket: None, tls: false, ca_file: None };
    let started = Instant::now();
    let e = Session::connect(ep, None, quick()).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::Timeout, "{e}");
    assert!(started.elapsed() < Duration::from_secs(5));
    hold.abort();

    // A listener that answers with something that is not RESP, and one that
    // claims an absurd length.
    for garbage in [&b"HTTP/1.1 400 Bad Request\r\n\r\n"[..], b"$99999999999999\r\n", b"*1\r\n?x\r\n"] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let bytes = garbage.to_vec();
        let t = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut s, _)) = l.accept().await {
                let mut b = [0u8; 256];
                let _ = s.read(&mut b).await;
                let _ = s.write_all(&bytes).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        let ep = Endpoint { host: "127.0.0.1".into(), port, socket: None, tls: false, ca_file: None };
        let e = Session::connect(ep, None, quick()).await.err().unwrap();
        assert_eq!(e.kind, ErrorKind::Protocol, "{e}");
        t.abort();
    }

    // Invalid endpoints never reach the network.
    let ep = Endpoint { host: " ".into(), port: 1, socket: None, tls: false, ca_file: None };
    assert_eq!(Session::connect(ep, None, quick()).await.err().unwrap().kind, ErrorKind::Invalid);
    let ep = Endpoint { host: "h".into(), port: 0, socket: None, tls: false, ca_file: None };
    assert_eq!(Session::connect(ep, None, quick()).await.err().unwrap().kind, ErrorKind::Invalid);
}

#[tokio::test]
async fn reconnects_after_the_connection_or_the_server_goes_away() {
    let Some(bin) = server_bin() else {
        eprintln!("SKIPPED: no DiskDB server binary (set DISKDB_SERVER_BIN)");
        return;
    };
    let dir = temp_dir("reconn");
    let port = free_port();
    let mut server = start_diskdb_in(&bin, dir.clone(), port, &[]);
    server.keep_dir = true;
    let ep = server.endpoint();
    seed(&mut raw(&ep, None).await, vec![c(&["SET", "k", "v"])]).await;
    let mut s = Session::connect(ep.clone(), None, quick()).await.unwrap();
    assert_eq!(text(&s.read_string(&key("k"), 100, false).await.unwrap().value), "v");

    // Server gone: a clear error, and the session stays usable.
    server.stop();
    let e = s.read_string(&key("k"), 100, false).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::Disconnected, "{e}");
    assert!(!s.is_connected());
    let e = s.status().await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::Disconnected, "{e}");

    // Server back on the same port with the same data: the next call
    // reconnects by itself.
    drop(server);
    let mut again = start_diskdb_in(&bin, dir.clone(), port, &[]);
    again.keep_dir = false;
    assert_eq!(text(&s.read_string(&key("k"), 100, false).await.unwrap().value), "v");
    assert!(s.is_connected());
    assert!(s.status().await.unwrap().reconnects >= 1);
}

// ---- scanning ---------------------------------------------------------------

/// Walks the whole key space in pages and checks paging, MATCH and the type
/// filter. Works against any server that has SCAN.
async fn scan_checks(ep: &Endpoint) {
    let mut conn = raw(ep, None).await;
    let mut cmds = Vec::new();
    for i in 0..2000 {
        cmds.push(c(&["SET", &format!("user:{i:04}"), "x"]));
    }
    for i in 0..400 {
        cmds.push(c(&["HSET", &format!("session:{i:03}"), "f", "v"]));
    }
    for i in 0..100 {
        cmds.push(c(&["RPUSH", &format!("queue:{i:02}"), "a"]));
    }
    cmds.push(c(&["SET", "plain", "x"]));
    cmds.push(vec![b"SET".to_vec(), b"bin:\x00\x01".to_vec(), b"x".to_vec()]);
    seed(&mut conn, cmds).await;

    let mut s = session(ep).await;
    assert!(s.caps().scan);
    assert_eq!(s.total_keys().await.unwrap(), 2502);

    // Whole walk, in pages.
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut cursor = "0".to_string();
    let mut pages = 0;
    loop {
        let page = s.scan_page(&cursor, None, None, 500).await.unwrap();
        pages += 1;
        for k in &page.keys {
            seen.insert(k.to_bytes().unwrap());
        }
        assert_eq!(page.done, page.cursor == "0");
        if page.done {
            break;
        }
        cursor = page.cursor;
        assert!(pages < 200, "the walk does not end");
    }
    assert_eq!(seen.len(), 2502);
    assert!(pages >= 2, "a 2,502-key walk asked for 500 at a time came back in {pages} page(s)");
    assert!(seen.contains(&b"bin:\x00\x01"[..]), "key names with control characters survive");

    // MATCH.
    let mut matched = HashSet::new();
    let mut cursor = "0".to_string();
    loop {
        let page = s.scan_page(&cursor, Some("session:*"), None, 1000).await.unwrap();
        matched.extend(page.keys.iter().map(|k| k.to_bytes().unwrap()));
        if page.done {
            break;
        }
        cursor = page.cursor;
    }
    assert_eq!(matched.len(), 400);
    assert!(matched.iter().all(|k| k.starts_with(b"session:")));

    // Type filter, with and without a pattern.
    let mut lists = HashSet::new();
    let mut cursor = "0".to_string();
    loop {
        let page = s.scan_page(&cursor, None, Some("list"), 1000).await.unwrap();
        lists.extend(page.keys.iter().map(|k| k.to_bytes().unwrap()));
        if page.done {
            break;
        }
        cursor = page.cursor;
    }
    assert_eq!(lists.len(), 100);
    assert!(lists.iter().all(|k| k.starts_with(b"queue:")));

    let mut cursor = "0".to_string();
    let mut none = 0;
    loop {
        let page = s.scan_page(&cursor, Some("user:*"), Some("hash"), 1000).await.unwrap();
        none += page.keys.len();
        if page.done {
            break;
        }
        cursor = page.cursor;
    }
    assert_eq!(none, 0);

    // Arguments from the UI are validated.
    assert_eq!(s.scan_page("abc", None, None, 10).await.err().unwrap().kind, ErrorKind::Invalid);
    assert_eq!(s.scan_page("0", None, Some("bogus"), 10).await.err().unwrap().kind, ErrorKind::Invalid);
}

#[tokio::test]
async fn scan_paging_against_diskdb() {
    let Some(server) = start_diskdb("scan", &[]) else { return };
    let mut s = session(&server.endpoint()).await;
    if !s.caps().scan {
        // This server build has no SCAN: the viewer must say so instead of
        // failing in some other way.
        let e = s.scan_page("0", None, None, 100).await.err().unwrap();
        assert_eq!(e.kind, ErrorKind::Unsupported, "{e}");
        assert!(e.message.contains("Upgrade DiskDB"), "{e}");
        assert!(!s.status().await.unwrap().caps.scan);
        eprintln!("NOTE: this DiskDB binary has no SCAN command; key listing was checked to fail cleanly");
        return;
    }
    scan_checks(&server.endpoint()).await;
}

#[tokio::test]
async fn scan_paging_against_redis() {
    let Some(server) = start_redis("rscan") else {
        eprintln!("SKIPPED: no redis-server binary for the SCAN reference test");
        return;
    };
    scan_checks(&server.endpoint()).await;

    // Redis takes any type name in SCAN ... TYPE without knowing it, and
    // none of its types is called "json": the viewer must not take its
    // silence for an answer, and filters JSON documents itself.
    let mut s = session(&server.endpoint()).await;
    assert!(s.caps().scan_type && !s.caps().scan_type_json, "{:?}", s.caps());
    let (keys, examined) = walk(&mut s, None, Some("json"), 1000).await;
    assert!(keys.is_empty());
    assert_eq!(examined, 2502, "every key was fetched and its type asked for");
}

/// DiskDB refuses bytes that are not UTF-8, so the fully binary-safe path
/// (key names and values of arbitrary bytes) is checked against Redis.
#[tokio::test]
async fn arbitrary_bytes_round_trip_against_redis() {
    let Some(server) = start_redis("rbin") else {
        eprintln!("SKIPPED: no redis-server binary for the binary round-trip test");
        return;
    };
    let ep = server.endpoint();
    let all: Vec<u8> = (0..=255u8).collect();
    let name = vec![0xffu8, 0x00, b'\r', b'\n', 0xfe];
    seed(&mut raw(&ep, None).await, vec![vec![b"SET".to_vec(), name.clone(), all.clone()]]).await;
    let mut s = session(&ep).await;
    assert_eq!(s.status().await.unwrap().server, "Redis");
    let page = s.scan_page("0", None, None, 100).await.unwrap();
    assert_eq!(page.keys.len(), 1);
    let k = page.keys[0].clone();
    assert!(k.hex.is_some());
    assert_eq!(k.to_bytes().unwrap(), name);
    // The blob goes to the web view as JSON and comes back unchanged.
    let k: Blob = serde_json::from_str(&serde_json::to_string(&k).unwrap()).unwrap();
    assert_eq!(s.key_meta(std::slice::from_ref(&k)).await.unwrap()[0].size, Some(256));
    let v = s.read_string(&k, 4096, false).await.unwrap().value;
    assert_eq!(v.to_bytes().unwrap(), all);
    s.set_editing(true);
    let reversed: Vec<u8> = all.iter().rev().copied().collect();
    s.set_string(&k, &Blob::full(&reversed)).await.unwrap();
    assert_eq!(s.read_string(&k, 4096, false).await.unwrap().value.to_bytes().unwrap(), reversed);
    assert!(s.hash_set(&key("h"), &Blob::full(&[0xc0, 0x80]), &Blob::full(&[0xff])).await.unwrap());
    let page = s.read_hash(&key("h"), "0", 10).await.unwrap();
    assert_eq!(page.entries[0].field.to_bytes().unwrap(), vec![0xc0, 0x80]);
    assert_eq!(page.entries[0].value.to_bytes().unwrap(), vec![0xff]);
    assert!(s.delete_key(&k).await.unwrap());
}

/// A scripted RESP server with the shape of DiskDB's `SCAN`:
/// `SCAN cursor [MATCH p] [COUNT n] [TYPE t]`, decimal cursors, pages that
/// may be empty with a non-zero cursor, and `ERR invalid cursor` for a
/// position it does not know. Keys are `k:0000`..; every third position
/// yields an empty page. Unlike DiskDB, its `TYPE` refuses `json`: it stands
/// for a server on which the viewer has to find JSON documents itself.
async fn scripted_scan_server(total: usize, forget_cursor_once: bool) -> (Endpoint, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let forgot = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(!forget_cursor_once));
    let task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let forgot = forgot.clone();
            tokio::spawn(async move {
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    // Answer every complete request in the buffer.
                    loop {
                        let parsed = diskdb_viewer::resp::parse(&buf);
                        let Ok(diskdb_viewer::resp::Parsed::Complete(v, used)) = parsed else { break };
                        buf.drain(..used);
                        let args: Vec<String> =
                            v.into_array().unwrap_or_default().iter().filter_map(|a| a.as_text()).collect();
                        let name = args.first().map(|s| s.to_ascii_uppercase()).unwrap_or_default();
                        let reply: Vec<u8> = match name.as_str() {
                            "PING" => b"+PONG\r\n".to_vec(),
                            "DBSIZE" => format!(":{total}\r\n").into_bytes(),
                            "TYPE" => b"+string\r\n".to_vec(),
                            "INFO" => b"$24\r\nserver:diskdb\r\nversion:9\r\n".to_vec(),
                            "SCAN" => {
                                let cursor: usize = args[1].parse().unwrap_or(usize::MAX);
                                let opt = |n: &str| {
                                    args.iter().position(|a| a.eq_ignore_ascii_case(n)).and_then(|i| args.get(i + 1)).cloned()
                                };
                                let ty = opt("TYPE");
                                if ty.as_deref().is_some_and(|t| !["string", "list", "set", "zset", "hash", "stream"].contains(&t)) {
                                    b"-ERR syntax error\r\n".to_vec()
                                } else if cursor > total || (cursor >= 200 && !forgot.swap(true, std::sync::atomic::Ordering::SeqCst)) {
                                    b"-ERR invalid cursor\r\n".to_vec()
                                } else {
                                    let step = 100usize;
                                    let end = (cursor + step).min(total);
                                    // Every third page is empty although the walk goes on.
                                    let empty = (cursor / step) % 3 == 1;
                                    let prefix = opt("MATCH").map(|p| p.trim_end_matches('*').to_string());
                                    let keys: Vec<String> = if empty || ty.as_deref().is_some_and(|t| t != "string") {
                                        Vec::new()
                                    } else {
                                        (cursor..end)
                                            .map(|i| format!("k:{i:04}"))
                                            .filter(|k| prefix.as_deref().is_none_or(|p| k.starts_with(p)))
                                            .collect()
                                    };
                                    let next = if end >= total { 0 } else { end };
                                    let next = next.to_string();
                                    let mut out = format!("*2\r\n${}\r\n{}\r\n*{}\r\n", next.len(), next, keys.len());
                                    for k in keys {
                                        out.push_str(&format!("${}\r\n{}\r\n", k.len(), k));
                                    }
                                    out.into_bytes()
                                }
                            }
                            _ => b"-ERR unknown command\r\n".to_vec(),
                        };
                        if sock.write_all(&reply).await.is_err() {
                            return;
                        }
                    }
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
            });
        }
    });
    let ep = Endpoint { host: "127.0.0.1".into(), port, socket: None, tls: false, ca_file: None };
    (ep, task)
}

/// The paging rules against a scripted server, for what a real DiskDB does
/// not do on demand: empty pages at fixed places, a `TYPE` that refuses
/// `json`, and a cursor forgotten in the middle of a walk.
#[tokio::test]
async fn scan_contract_against_a_scripted_server() {
    let (ep, task) = scripted_scan_server(1000, false).await;
    let mut s = session(&ep).await;
    assert!(s.caps().scan && s.caps().scan_type);
    assert!(!s.caps().scan_type_json, "this server refuses TYPE json");
    assert_eq!(s.status().await.unwrap().server, "DiskDB");

    // Empty pages with a non-zero cursor do not end the walk.
    let mut seen = HashSet::new();
    let mut cursor = "0".to_string();
    let mut calls = 0;
    loop {
        let page = s.scan_page(&cursor, None, None, 150).await.unwrap();
        calls += 1;
        seen.extend(page.keys.iter().map(|k| k.to_bytes().unwrap()));
        if page.done {
            break;
        }
        assert_ne!(page.cursor, "0");
        cursor = page.cursor;
        assert!(calls < 50);
    }
    // Pages 1, 4 and 7 of ten are empty.
    assert_eq!(seen.len(), 700);

    // MATCH and a server-side TYPE filter are passed on.
    let page = s.scan_page("0", Some("k:000*"), None, 5000).await.unwrap();
    assert_eq!(page.keys.len(), 10);
    assert!(page.done);
    let page = s.scan_page("0", None, Some("hash"), 5000).await.unwrap();
    assert!(page.keys.is_empty() && page.done);
    let page = s.scan_page("0", None, Some("string"), 5000).await.unwrap();
    assert_eq!(page.keys.len(), 700);
    // This server refused TYPE json when the viewer asked at connect time,
    // so the viewer does not send it and filters with TYPE itself.
    let page = s.scan_page("0", None, Some("json"), 5000).await.unwrap();
    assert!(page.keys.is_empty() && page.done);

    // A cursor the server does not know is reported as such.
    let e = s.scan_page("5000", None, None, 100).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::StaleCursor, "{e}");
    task.abort();

    // A server that forgets the position in the middle of a walk: the
    // error is StaleCursor and a walk restarted from 0 completes.
    let (ep, task) = scripted_scan_server(600, true).await;
    let mut s = session(&ep).await;
    let first = s.scan_page("0", None, None, 100).await.unwrap();
    assert!(!first.done);
    let mut cursor = first.cursor;
    let mut stale = None;
    for _ in 0..10 {
        match s.scan_page(&cursor, None, None, 100).await {
            Ok(p) if p.done => break,
            Ok(p) => cursor = p.cursor,
            Err(e) => {
                stale = Some(e);
                break;
            }
        }
    }
    assert_eq!(stale.expect("the scripted server forgets one cursor").kind, ErrorKind::StaleCursor);
    let all = s.scan_page("0", None, None, 5000).await.unwrap();
    assert!(all.done);
    assert_eq!(all.keys.len(), 400);
    task.abort();
}

/// How many times the server has run `TYPE`, from `INFO commandstats`.
async fn type_calls(conn: &mut Connection) -> u64 {
    let replies = conn.request(&[c(&["INFO", "commandstats"])]).await.unwrap();
    let info = replies[0].as_text().unwrap_or_default();
    info.lines()
        .find_map(|l| l.strip_prefix("cmdstat_type:calls="))
        .and_then(|rest| rest.split(',').next())
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0)
}

/// Every key of a walk with these filters, and what the pages said was
/// looked at.
async fn walk(s: &mut Session, pattern: Option<&str>, kind: Option<&str>, want: u32) -> (Vec<String>, u64) {
    let (mut keys, mut examined) = (Vec::new(), 0);
    let mut cursor = "0".to_string();
    for _ in 0..1000 {
        let page = s.scan_page(&cursor, pattern, kind, want).await.unwrap();
        keys.extend(page.keys.iter().map(|k| text(k).to_string()));
        examined += page.examined;
        if page.done {
            return (keys, examined);
        }
        cursor = page.cursor;
    }
    panic!("the walk does not end");
}

/// DiskDB's own `SCAN`: the pattern and the type, `json` included, are
/// filtered by the server, and keys come in order, each once.
#[tokio::test]
async fn diskdb_filters_by_pattern_and_type_on_the_server() {
    let Some(server) = start_diskdb("sfilter", &[]) else { return };
    let ep = server.endpoint();
    let mut s = session(&ep).await;
    if !s.caps().scan {
        eprintln!("NOTE: this DiskDB binary has no SCAN command; skipped");
        return;
    }
    let caps = s.caps().clone();
    assert!(caps.scan_type && caps.scan_type_json, "{caps:?}");

    let mut conn = raw(&ep, None).await;
    let mut cmds = Vec::new();
    for i in 0..12_000 {
        cmds.push(c(&["SET", &format!("user:{i:05}"), "x"]));
    }
    for i in 0..20 {
        cmds.push(c(&["JSON.SET", &format!("doc:{i:02}"), "$", "{\"n\":1}"]));
        cmds.push(c(&["HSET", &format!("session:{i:02}"), "f", "v"]));
    }
    for i in 0..5 {
        cmds.push(c(&["XADD", &format!("events:{i}"), "*", "f", "v"]));
        cmds.push(c(&["ZADD", &format!("board:{i}"), "1", "m"]));
        cmds.push(c(&["SADD", &format!("tags:{i}"), "m"]));
        cmds.push(c(&["RPUSH", &format!("queue:{i}"), "m"]));
    }
    seed(&mut conn, cmds).await;
    let before = type_calls(&mut conn).await;

    // No filter: every key once, in ascending order, and all of them counted.
    let (all, examined) = walk(&mut s, None, None, 5000).await;
    assert_eq!(all.len(), 12_060);
    assert!(all.windows(2).all(|w| w[0] < w[1]), "ascending, no key twice");
    assert_eq!(examined, 12_060);

    for (kind, prefix, count) in [
        ("json", "doc:", 20),
        ("hash", "session:", 20),
        ("stream", "events:", 5),
        ("zset", "board:", 5),
        ("set", "tags:", 5),
        ("list", "queue:", 5),
        ("string", "user:", 12_000),
    ] {
        let (keys, _) = walk(&mut s, None, Some(kind), 5000).await;
        assert_eq!(keys.len(), count, "TYPE {kind}");
        assert!(keys.iter().all(|k| k.starts_with(prefix)), "TYPE {kind}");
    }
    let (keys, _) = walk(&mut s, Some("*:0[0-4]"), Some("json"), 100).await;
    assert_eq!(keys, ["doc:00", "doc:01", "doc:02", "doc:03", "doc:04"]);
    let (keys, _) = walk(&mut s, Some("user:0001?"), None, 100).await;
    assert_eq!(keys.len(), 10);
    let (keys, _) = walk(&mut s, Some("*9999"), None, 1000).await;
    assert_eq!(keys, ["user:09999"]);
    assert!(walk(&mut s, Some("USER:*"), None, 100).await.0.is_empty(), "patterns are case-sensitive");

    // A filtered page can be empty while the walk goes on: the first 5,000
    // keys looked at hold no stream.
    let page = s.scan_page("0", None, Some("stream"), 100).await.unwrap();
    assert!(page.examined > 0);

    // The server did all of the filtering: the viewer sent no TYPE.
    assert_eq!(type_calls(&mut conn).await, before, "the viewer asked for the type of keys itself");
}

/// A restarted DiskDB does not know the cursors it issued before: the
/// viewer reports that as a stale cursor, and a walk from 0 lists everything.
#[tokio::test]
async fn a_cursor_from_before_a_restart_is_stale_and_the_walk_starts_again() {
    let Some(bin) = server_bin() else {
        eprintln!("SKIPPED: no DiskDB server binary (set DISKDB_SERVER_BIN)");
        return;
    };
    let dir = temp_dir("stale");
    let port = free_port();
    let mut server = start_diskdb_in(&bin, dir.clone(), port, &[]);
    server.keep_dir = true;
    let ep = server.endpoint();
    let mut s = session(&ep).await;
    if !s.caps().scan {
        server.keep_dir = false;
        eprintln!("NOTE: this DiskDB binary has no SCAN command; skipped");
        return;
    }
    let cmds = (0..500).map(|i| c(&["SET", &format!("k:{i:03}"), "x"])).collect();
    seed(&mut raw(&ep, None).await, cmds).await;

    let first = s.scan_page("0", None, None, 100).await.unwrap();
    assert!(!first.done && first.keys.len() >= 100);

    server.stop();
    drop(server);
    let mut again = start_diskdb_in(&bin, dir.clone(), port, &[]);
    again.keep_dir = false;

    // The session reconnects by itself; the position is what is lost.
    let e = s.scan_page(&first.cursor, None, None, 100).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::StaleCursor, "{e}");
    assert!(e.message.contains("invalid cursor"), "{e}");
    let (keys, _) = walk(&mut s, None, None, 100).await;
    assert_eq!(keys.len(), 500);

    // So is a cursor the server never issued.
    let e = s.scan_page("123456789", None, None, 100).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::StaleCursor, "{e}");
}

// ---- reading values -----------------------------------------------------------

#[tokio::test]
async fn key_meta_reports_type_ttl_and_size() {
    let Some(server) = start_diskdb("meta", &[]) else { return };
    let ep = server.endpoint();
    seed(
        &mut raw(&ep, None).await,
        vec![
            c(&["SET", "s", "hello"]),
            c(&["SET", "s:ttl", "x", "EX", "1000"]),
            c(&["HSET", "h", "a", "1", "b", "2"]),
            c(&["RPUSH", "l", "a", "b", "c"]),
            c(&["SADD", "set", "a", "b", "c", "d"]),
            c(&["ZADD", "z", "1", "a", "2", "b"]),
            c(&["XADD", "x", "1-1", "f", "v"]),
            c(&["JSON.SET", "j", "$", r#"{"a":1}"#]),
        ],
    )
    .await;
    let mut s = session(&ep).await;
    let names = ["s", "s:ttl", "h", "l", "set", "z", "x", "j", "missing"];
    let keys: Vec<Blob> = names.iter().map(|n| key(n)).collect();
    let m = s.key_meta(&keys).await.unwrap();
    let kinds: Vec<&str> = m.iter().map(|x| x.kind.as_str()).collect();
    assert_eq!(kinds, ["string", "string", "hash", "list", "set", "zset", "stream", "json", "none"]);
    let sizes: Vec<Option<u64>> = m.iter().map(|x| x.size).collect();
    assert_eq!(sizes, [Some(5), Some(1), Some(2), Some(3), Some(4), Some(2), Some(1), None, None]);
    assert_eq!(m[0].ttl_ms, -1);
    assert!(m[1].ttl_ms > 990_000 && m[1].ttl_ms <= 1_000_000, "{}", m[1].ttl_ms);
    assert_eq!(m[8].ttl_ms, -2);
    assert!(s.key_meta(&[]).await.unwrap().is_empty());
    let too_many = vec![key("s"); 1001];
    assert_eq!(s.key_meta(&too_many).await.err().unwrap().kind, ErrorKind::Invalid);
}

#[tokio::test]
async fn strings_text_binary_truncation_and_json_documents() {
    let Some(server) = start_diskdb("str", &[]) else { return };
    let ep = server.endpoint();
    let big = "ab\u{00e9}".repeat(50_000); // 200,000 bytes
    // DiskDB stores valid UTF-8 only; control characters make a value
    // "binary" for the viewer, which then shows it as hex.
    let binary: Vec<u8> = (0..=127u8).cycle().take(1000).collect();
    seed(
        &mut raw(&ep, None).await,
        vec![
            c(&["SET", "t", "plain text"]),
            c(&["SET", "big", &big]),
            vec![b"SET".to_vec(), b"bin".to_vec(), binary.clone()],
            c(&["SET", "empty", ""]),
            c(&["JSON.SET", "doc", "$", r#"{"name":"Ada","tags":["a","b"]}"#]),
            c(&["HSET", "h", "f", "v"]),
        ],
    )
    .await;
    let mut s = session(&ep).await;

    let v = s.read_string(&key("t"), 65536, false).await.unwrap().value;
    assert_eq!((text(&v), v.len, v.truncated), ("plain text", 10, false));

    let v = s.read_string(&key("big"), 1000, false).await.unwrap().value;
    assert!(v.truncated);
    assert_eq!(v.len, 200_000);
    let got = text(&v);
    assert!(got.len() <= 1000 && got.len() >= 997, "{}", got.len());
    assert!(big.starts_with(got));
    let v = s.read_string(&key("big"), 400_000, false).await.unwrap().value;
    assert!(!v.truncated);
    assert_eq!(text(&v), big);

    let v = s.read_string(&key("bin"), 100, false).await.unwrap().value;
    assert!(v.text.is_none() && v.truncated);
    assert_eq!(v.len, 1000);
    assert_eq!(v.hex.as_deref().unwrap().len(), 200);
    assert!(v.hex.as_deref().unwrap().starts_with("000102030405"));
    let v = s.read_string(&key("bin"), 4096, false).await.unwrap().value;
    assert_eq!(v.to_bytes().unwrap(), binary);

    let v = s.read_string(&key("empty"), 100, false).await.unwrap().value;
    assert_eq!((text(&v), v.len), ("", 0));

    assert_eq!(s.read_string(&key("nope"), 100, false).await.err().unwrap().kind, ErrorKind::Missing);
    assert_eq!(s.read_string(&key("h"), 100, false).await.err().unwrap().kind, ErrorKind::WrongType);

    let v = s.read_json(&key("doc"), 65536).await.unwrap().value;
    let parsed: serde_json::Value = serde_json::from_str(text(&v)).unwrap();
    assert_eq!(parsed["name"], "Ada");
    let v = s.read_json(&key("doc"), 5).await.unwrap().value;
    assert!(v.truncated);
    assert!(s.read_json(&key("nope"), 100).await.is_err());
}

#[tokio::test]
async fn hashes_page_with_hscan() {
    let Some(server) = start_diskdb("hash", &[]) else { return };
    let ep = server.endpoint();
    let long = "v".repeat(10_000);
    let mut cmds = Vec::new();
    for i in 0..250 {
        cmds.push(c(&["HSET", "h", &format!("field:{i:03}"), &format!("value {i}")]));
    }
    cmds.push(c(&["HSET", "h", "long", &long]));
    cmds.push(vec![b"HSET".to_vec(), b"h".to_vec(), b"bin\x00field".to_vec(), vec![0x7f, 0x00]]);
    cmds.push(c(&["SET", "str", "x"]));
    seed(&mut raw(&ep, None).await, cmds).await;
    let mut s = session(&ep).await;

    let mut cursor = "0".to_string();
    let mut fields: HashSet<Vec<u8>> = HashSet::new();
    let mut pages = 0;
    let mut long_field = None;
    let mut bin_field = None;
    loop {
        let page = s.read_hash(&key("h"), &cursor, 100).await.unwrap();
        pages += 1;
        assert_eq!(page.len, 252);
        assert!(page.entries.len() <= 100);
        for e in &page.entries {
            assert!(fields.insert(e.field.to_bytes().unwrap()), "a field came twice");
            if e.field.text.as_deref() == Some("long") {
                assert!(e.value.truncated);
                assert_eq!(e.value.len, 10_000);
                assert_eq!(text(&e.value).len(), 4096);
                long_field = Some(e.field.clone());
            }
            if e.field.hex.is_some() {
                assert_eq!(e.value.hex.as_deref(), Some("7f00"));
                bin_field = Some(e.field.clone());
            }
        }
        if page.done {
            break;
        }
        cursor = page.cursor;
        assert!(pages < 10);
    }
    assert_eq!(fields.len(), 252);
    assert_eq!(pages, 3);

    let full = s.read_hash_field(&key("h"), &long_field.unwrap()).await.unwrap();
    assert_eq!(text(&full), long);
    let b = s.read_hash_field(&key("h"), &bin_field.unwrap()).await.unwrap();
    assert_eq!(b.to_bytes().unwrap(), vec![0x7f, 0x00]);
    assert_eq!(s.read_hash_field(&key("h"), &key("nope")).await.err().unwrap().kind, ErrorKind::Missing);

    assert_eq!(s.read_hash(&key("str"), "0", 100).await.err().unwrap().kind, ErrorKind::WrongType);
    let missing = s.read_hash(&key("nope"), "0", 100).await.unwrap();
    assert_eq!((missing.len, missing.entries.len(), missing.done), (0, 0, true));
    assert_eq!(s.read_hash(&key("h"), "x", 100).await.err().unwrap().kind, ErrorKind::Invalid);
}

#[tokio::test]
async fn lists_page_from_the_head_and_jump_to_the_tail() {
    let Some(server) = start_diskdb("list", &[]) else { return };
    let ep = server.endpoint();
    let long = "z".repeat(9000);
    let mut cmds: Vec<Vec<Vec<u8>>> = (0..250).map(|i| c(&["RPUSH", "l", &format!("item {i}")])).collect();
    cmds.push(c(&["RPUSH", "l", &long]));
    seed(&mut raw(&ep, None).await, cmds).await;
    let mut s = session(&ep).await;

    let p = s.read_list(&key("l"), 0, 100).await.unwrap();
    assert_eq!((p.len, p.start, p.items.len()), (251, 0, 100));
    assert_eq!(text(&p.items[0]), "item 0");
    assert_eq!(text(&p.items[99]), "item 99");
    let p = s.read_list(&key("l"), 100, 100).await.unwrap();
    assert_eq!(text(&p.items[0]), "item 100");
    // Tail: the UI asks for the last page by index.
    let p = s.read_list(&key("l"), 251 - 100, 100).await.unwrap();
    assert_eq!(p.items.len(), 100);
    assert_eq!(text(&p.items[98]), "item 249");
    assert!(p.items[99].truncated);
    assert_eq!(p.items[99].len, 9000);
    let full = s.read_list_item(&key("l"), 250).await.unwrap();
    assert_eq!(text(&full), long);
    assert_eq!(s.read_list_item(&key("l"), 999).await.err().unwrap().kind, ErrorKind::Missing);
    // Past the end, and an absurd index.
    assert!(s.read_list(&key("l"), 251, 100).await.unwrap().items.is_empty());
    assert!(s.read_list(&key("l"), u64::MAX, 100).await.unwrap().items.is_empty());
}

#[tokio::test]
async fn sets_page_with_sscan() {
    let Some(server) = start_diskdb("set", &[]) else { return };
    let ep = server.endpoint();
    let mut cmds: Vec<Vec<Vec<u8>>> = (0..250).map(|i| c(&["SADD", "s", &format!("member:{i:03}")])).collect();
    cmds.push(vec![b"SADD".to_vec(), b"s".to_vec(), vec![0, 1, 2]]);
    seed(&mut raw(&ep, None).await, cmds).await;
    let mut s = session(&ep).await;
    let mut cursor = "0".to_string();
    let mut all: HashSet<Vec<u8>> = HashSet::new();
    let mut pages = 0;
    loop {
        let page = s.read_set(&key("s"), &cursor, 100).await.unwrap();
        pages += 1;
        assert_eq!(page.len, 251);
        for m in &page.members {
            assert!(all.insert(m.to_bytes().unwrap()));
        }
        if page.done {
            break;
        }
        cursor = page.cursor;
        assert!(pages < 10);
    }
    assert_eq!(all.len(), 251);
    assert!(all.contains(&vec![0u8, 1, 2]));
    assert_eq!(pages, 3);
}

#[tokio::test]
async fn sorted_sets_page_in_both_directions() {
    let Some(server) = start_diskdb("zset", &[]) else { return };
    let ep = server.endpoint();
    let cmds: Vec<Vec<Vec<u8>>> =
        (0..250).map(|i| c(&["ZADD", "z", &format!("{}.5", i), &format!("m{i:03}")])).collect();
    seed(&mut raw(&ep, None).await, cmds).await;
    let mut s = session(&ep).await;

    let p = s.read_zset(&key("z"), 0, 100, false).await.unwrap();
    assert_eq!((p.len, p.items.len()), (250, 100));
    assert_eq!((p.items[0].rank, text(&p.items[0].member), p.items[0].score.as_str()), (0, "m000", "0.5"));
    assert_eq!((p.items[99].rank, text(&p.items[99].member)), (99, "m099"));
    let p = s.read_zset(&key("z"), 200, 100, false).await.unwrap();
    assert_eq!(p.items.len(), 50);
    assert_eq!((p.items[49].rank, text(&p.items[49].member), p.items[49].score.as_str()), (249, "m249", "249.5"));

    let p = s.read_zset(&key("z"), 0, 100, true).await.unwrap();
    assert_eq!(p.items.len(), 100);
    assert_eq!((p.items[0].rank, text(&p.items[0].member)), (249, "m249"));
    assert_eq!((p.items[99].rank, text(&p.items[99].member)), (150, "m150"));
    let p = s.read_zset(&key("z"), 200, 100, true).await.unwrap();
    assert_eq!(p.items.len(), 50);
    assert_eq!((p.items[0].rank, text(&p.items[0].member)), (49, "m049"));
    assert_eq!((p.items[49].rank, text(&p.items[49].member)), (0, "m000"));

    assert!(s.read_zset(&key("z"), 250, 100, false).await.unwrap().items.is_empty());
    assert!(s.read_zset(&key("z"), 250, 100, true).await.unwrap().items.is_empty());
    assert_eq!(s.read_zset(&key("nope"), 0, 100, true).await.unwrap().len, 0);
}

#[tokio::test]
async fn streams_page_through_every_entry_once() {
    let Some(server) = start_diskdb("stream", &[]) else { return };
    let ep = server.endpoint();
    let long = "p".repeat(6000);
    let mut cmds: Vec<Vec<Vec<u8>>> = (1..=250)
        .map(|i| c(&["XADD", "x", &format!("{}-{}", 1000 + i / 3, i % 3), "order", &i.to_string(), "status", "paid"]))
        .collect();
    cmds.push(c(&["XADD", "x", "5000-0", "payload", &long]));
    seed(&mut raw(&ep, None).await, cmds).await;
    let mut s = session(&ep).await;

    let mut ids: Vec<String> = Vec::new();
    let mut edge: Option<String> = None;
    let mut newest_first = None;
    let mut pages = 0;
    loop {
        let p = s.read_stream(&key("x"), edge.as_deref(), 100).await.unwrap();
        pages += 1;
        assert_eq!(p.len, 251);
        assert_eq!(*newest_first.get_or_insert(p.newest_first), p.newest_first);
        for e in &p.entries {
            ids.push(e.id.clone());
        }
        if p.done || p.entries.is_empty() {
            break;
        }
        edge = p.entries.last().map(|e| e.id.clone());
        assert!(pages < 10);
    }
    assert_eq!(ids.len(), 251);
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 251, "an entry came twice");
    assert_eq!(pages, 3);
    let newest_first = newest_first.unwrap();
    assert_eq!(s.caps().xrevrange, Some(newest_first));
    if newest_first {
        assert_eq!(ids[0], "5000-0");
        assert_eq!(ids[250], "1000-1");
    } else {
        eprintln!("NOTE: this server has no XREVRANGE; streams were paged oldest first");
        assert_eq!(ids[0], "1000-1");
        assert_eq!(ids[250], "5000-0");
    }

    let first = s.read_stream(&key("x"), None, 100).await.unwrap();
    // The first entry shown is the newest (one long field) or the oldest (two fields).
    assert_eq!(first.entries[0].fields.len(), if newest_first { 1 } else { 2 });
    let e = s.read_stream_entry(&key("x"), "5000-0").await.unwrap();
    assert_eq!(text(&e.fields[0].field), "payload");
    assert_eq!(text(&e.fields[0].value), long);
    let e = s.read_stream_entry(&key("x"), "1001-0").await.unwrap();
    assert_eq!(text(&e.fields[0].value), "3");
    assert_eq!(text(&e.fields[1].field), "status");
    assert_eq!(s.read_stream_entry(&key("x"), "7-7").await.err().unwrap().kind, ErrorKind::Missing);
    assert_eq!(s.read_stream_entry(&key("x"), "bogus").await.err().unwrap().kind, ErrorKind::Invalid);
    assert_eq!(s.read_stream(&key("x"), Some("bogus"), 10).await.err().unwrap().kind, ErrorKind::Invalid);
}

// ---- read-only and editing ----------------------------------------------------

#[tokio::test]
async fn edits_are_refused_when_read_only_and_work_when_enabled() {
    let Some(server) = start_diskdb("edit", &[]) else { return };
    let ep = server.endpoint();
    let mut admin = raw(&ep, None).await;
    seed(
        &mut admin,
        vec![
            c(&["SET", "s", "old", "EX", "5000"]),
            c(&["SET", "gone", "x"]),
            c(&["HSET", "h", "a", "1", "b", "2"]),
        ],
    )
    .await;
    let mut s = session(&ep).await;
    assert!(!s.editing());

    // Read-only: every edit is refused before anything is sent.
    let k = |e: diskdb_viewer::error::ViewerError| e.kind;
    assert_eq!(k(s.delete_key(&key("gone")).await.unwrap_err()), ErrorKind::ReadOnly);
    assert_eq!(k(s.set_expiry(&key("gone"), 60).await.unwrap_err()), ErrorKind::ReadOnly);
    assert_eq!(k(s.remove_expiry(&key("s")).await.unwrap_err()), ErrorKind::ReadOnly);
    assert_eq!(k(s.set_string(&key("s"), &key("new")).await.unwrap_err()), ErrorKind::ReadOnly);
    assert_eq!(k(s.hash_set(&key("h"), &key("c"), &key("3")).await.unwrap_err()), ErrorKind::ReadOnly);
    assert_eq!(k(s.hash_del(&key("h"), &key("a")).await.unwrap_err()), ErrorKind::ReadOnly);
    // A refused command in a batch stops the whole batch.
    let e = s.exec(vec![c(&["GET", "s"]), c(&["DEL", "gone"])]).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::ReadOnly);
    // Nothing changed on the server.
    let m = s.key_meta(&[key("s"), key("gone"), key("h")]).await.unwrap();
    assert_eq!(m[1].kind, "string");
    assert!(m[0].ttl_ms > 0);
    assert_eq!(m[2].size, Some(2));
    assert_eq!(text(&s.read_string(&key("s"), 100, false).await.unwrap().value), "old");
    let stats = admin.request(&[c(&["INFO", "commandstats"])]).await.unwrap();
    let stats = stats[0].as_text().unwrap();
    assert!(!stats.contains("cmdstat_del:"), "DEL reached the server while read-only:\n{stats}");
    assert!(!stats.contains("cmdstat_persist:"), "{stats}");
    assert!(!stats.contains("cmdstat_hdel:"), "{stats}");

    // Commands the viewer never sends are refused in both modes.
    for editing in [false, true] {
        s.set_editing(editing);
        for bad in [
            c(&["FLUSHDB"]),
            c(&["BACKUP"]),
            c(&["SLOWLOG", "RESET"]),
            c(&["RPUSH", "l", "x"]),
            c(&["XADD", "x", "*", "f", "v"]),
            c(&["JSON.SET", "j", "$", "1"]),
            c(&["KEYS", "*"]),
            c(&["MULTI"]),
        ] {
            assert_eq!(s.exec(vec![bad]).await.unwrap_err().kind, ErrorKind::ReadOnly);
        }
    }

    // Editing on.
    s.set_editing(true);
    assert!(s.status().await.unwrap().editing);

    s.set_string(&key("s"), &key("new value")).await.unwrap();
    assert_eq!(text(&s.read_string(&key("s"), 100, false).await.unwrap().value), "new value");
    let ttl = s.key_meta(&[key("s")]).await.unwrap()[0].ttl_ms;
    assert!(ttl > 4_000_000, "editing a string must keep its expiry, got {ttl}");
    let binary = Blob::full(&[0u8, 1, 27, 127]);
    assert!(binary.hex.is_some());
    s.set_string(&key("s"), &binary).await.unwrap();
    assert_eq!(s.read_string(&key("s"), 100, false).await.unwrap().value.to_bytes().unwrap(), vec![0u8, 1, 27, 127]);
    // Bytes that are not UTF-8 are refused by this server; the error is
    // passed on and the value is unchanged.
    let not_utf8 = Blob::full(&[0xff, 0xfe]);
    let e = s.set_string(&key("s"), &not_utf8).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Server, "{e}");
    assert!(e.message.contains("UTF-8"), "{e}");
    assert_eq!(s.read_string(&key("s"), 100, false).await.unwrap().value.to_bytes().unwrap(), vec![0u8, 1, 27, 127]);

    assert!(s.remove_expiry(&key("s")).await.unwrap());
    assert!(!s.remove_expiry(&key("s")).await.unwrap());
    assert_eq!(s.key_meta(&[key("s")]).await.unwrap()[0].ttl_ms, -1);
    s.set_expiry(&key("s"), 120).await.unwrap();
    let ttl = s.key_meta(&[key("s")]).await.unwrap()[0].ttl_ms;
    assert!(ttl > 110_000 && ttl <= 120_000, "{ttl}");
    assert_eq!(k(s.set_expiry(&key("s"), 0).await.unwrap_err()), ErrorKind::Invalid);
    assert_eq!(k(s.set_expiry(&key("nope"), 10).await.unwrap_err()), ErrorKind::Missing);

    assert!(s.hash_set(&key("h"), &key("c"), &key("3")).await.unwrap());
    assert!(!s.hash_set(&key("h"), &key("a"), &key("one")).await.unwrap());
    assert_eq!(text(&s.read_hash_field(&key("h"), &key("a")).await.unwrap()), "one");
    assert!(s.hash_del(&key("h"), &key("b")).await.unwrap());
    assert!(!s.hash_del(&key("h"), &key("b")).await.unwrap());
    let page = s.read_hash(&key("h"), "0", 100).await.unwrap();
    let mut fields: Vec<&str> = page.entries.iter().map(|e| text(&e.field)).collect();
    fields.sort();
    assert_eq!(fields, ["a", "c"]);
    assert_eq!(k(s.hash_set(&key("s"), &key("f"), &key("v")).await.unwrap_err()), ErrorKind::WrongType);

    assert!(s.delete_key(&key("gone")).await.unwrap());
    assert!(!s.delete_key(&key("gone")).await.unwrap());
    assert_eq!(s.key_meta(&[key("gone")]).await.unwrap()[0].kind, "none");

    // A truncated blob can never be written back or used as a name.
    let cut = Blob { text: Some("par".into()), hex: None, len: 100, truncated: true };
    assert_eq!(k(s.set_string(&key("s"), &cut).await.unwrap_err()), ErrorKind::Invalid);
    assert_eq!(k(s.delete_key(&cut).await.unwrap_err()), ErrorKind::Invalid);

    // Back to read-only: refused again.
    s.set_editing(false);
    assert_eq!(k(s.delete_key(&key("s")).await.unwrap_err()), ErrorKind::ReadOnly);
}

// ---- server page ----------------------------------------------------------------

#[tokio::test]
async fn server_info_and_slow_log() {
    // A threshold of 1 ms and a large write make at least one slow entry
    // likely, but the test does not depend on it.
    let Some(server) = start_diskdb("info", &[("DISKDB_SLOWLOG_MS", "1")]) else { return };
    let ep = server.endpoint();
    let mut admin = raw(&ep, None).await;
    let mut big = c(&["SADD", "big"]);
    for i in 0..60_000 {
        big.push(format!("member-{i}").into_bytes());
    }
    seed(&mut admin, vec![big]).await;
    let mut s = session(&ep).await;
    let info = s.server_info().await.unwrap();
    let names: Vec<&str> = info.iter().map(|x| x.name.as_str()).collect();
    for wanted in ["Server", "Clients", "Memory", "Stats"] {
        assert!(names.contains(&wanted), "{names:?}");
    }
    let server_section = info.iter().find(|x| x.name == "Server").unwrap();
    assert!(server_section.entries.iter().any(|(k, v)| k == "server" && v == "diskdb"));

    let log = s.slowlog(50).await.unwrap();
    assert_eq!(log.len as usize, log.entries.len());
    for e in &log.entries {
        assert!(e.micros >= 1000, "{e:?}");
        assert!(e.time > 1_600_000_000);
        assert!(!e.command.is_empty());
    }
    if let Some(e) = log.entries.iter().find(|e| e.command.starts_with("SADD")) {
        assert!(e.command.contains("member-0"), "{}", e.command);
    } else {
        eprintln!("NOTE: the 60,000-member SADD was faster than 1 ms; no slow-log entry to inspect");
    }
    // The viewer cannot clear the slow log.
    s.set_editing(true);
    assert_eq!(s.exec(vec![c(&["SLOWLOG", "RESET"])]).await.unwrap_err().kind, ErrorKind::ReadOnly);
}

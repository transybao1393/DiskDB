//! Line-protocol input at the edges, on both servers and with real
//! sockets: a line that the connection ended before its terminator, the
//! size of a line before `AUTH`, and the count of failed `AUTH` attempts.

use diskdb::storage::rocksdb_storage::RocksDBStorage;
use diskdb::{Config, OptimizedServer, Password, Server};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;

const IO_TIMEOUT: Duration = Duration::from_secs(10);
const PASSWORD: &str = "line-test-password";

#[derive(Clone, Copy, Debug)]
enum Kind {
    Basic,
    Optimized,
}

const KINDS: [Kind; 2] = [Kind::Basic, Kind::Optimized];

async fn start(kind: Kind, configure: impl FnOnce(&mut Config)) -> (TempDir, u16) {
    let dir = TempDir::new().unwrap();
    let mut config = Config { server_port: 0, database_path: dir.path().join("db"), ..Config::default() };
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
    (dir, port)
}

struct Client {
    stream: BufReader<TcpStream>,
}

impl Client {
    async fn connect(port: u16) -> Self {
        Self { stream: BufReader::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap()) }
    }

    async fn send(&mut self, data: &[u8]) {
        // The server may close while a large request is still being sent.
        let _ = self.stream.get_mut().write_all(data).await;
    }

    /// One reply line; `None` once the server has closed the connection.
    async fn read_line(&mut self) -> Option<String> {
        let mut line = String::new();
        let n = timeout(IO_TIMEOUT, self.stream.read_line(&mut line))
            .await
            .expect("timed out waiting for a reply")
            .unwrap_or(0);
        (n > 0).then(|| line.trim_end().to_string())
    }

    async fn command(&mut self, command: &str) -> String {
        self.send(format!("{}\n", command).as_bytes()).await;
        self.read_line().await.expect("server closed the connection")
    }

    /// Finish sending and collect everything the server still says.
    async fn finish(mut self) -> String {
        self.stream.get_mut().shutdown().await.unwrap();
        let mut rest = String::new();
        timeout(IO_TIMEOUT, self.stream.read_to_string(&mut rest))
            .await
            .expect("the server did not close the connection")
            .unwrap();
        rest
    }
}

/// `SET k value` cut off by the end of the connection used to be executed
/// as far as it had arrived, storing `val` where the client meant `value`.
/// RESP never did that, and neither does Redis's inline protocol.
#[tokio::test]
async fn a_line_cut_off_by_the_end_of_the_connection_is_not_executed() {
    for kind in KINDS {
        let (_dir, port) = start(kind, |_| {}).await;

        let mut client = Client::connect(port).await;
        client.send(b"SET whole complete\nSET whole trunc").await;
        assert_eq!(client.finish().await, "OK\n", "{:?}: only the terminated line is answered", kind);

        let mut client = Client::connect(port).await;
        client.send(b"SET never val").await;
        assert_eq!(client.finish().await, "", "{:?}: an unterminated line gets no reply", kind);

        // `\r` alone does not end a line either.
        let mut client = Client::connect(port).await;
        client.send(b"SET never val\r").await;
        assert_eq!(client.finish().await, "", "{:?}", kind);

        let mut client = Client::connect(port).await;
        assert_eq!(client.command("GET whole").await, "complete", "{:?}: the cut-off SET was executed", kind);
        assert_eq!(client.command("EXISTS never").await, "0", "{:?}: the cut-off SET was executed", kind);
        // Both terminators still work.
        client.send(b"SET crlf yes\r\n").await;
        assert_eq!(client.read_line().await.as_deref(), Some("OK"), "{:?}", kind);
        assert_eq!(client.command("GET crlf").await, "yes", "{:?}", kind);
    }
}

/// With a password, a connection that has not authenticated may send lines
/// of at most 16 KiB, like RESP requests. It could send 1 MiB lines, which
/// the server buffered for a peer that had shown no password.
#[tokio::test]
async fn lines_are_capped_at_16_kib_before_auth() {
    const CAP: usize = 16 * 1024;
    for kind in KINDS {
        // The optimized server answers everything before `AUTH` with
        // NOAUTH, this refusal included.
        let refusal = match kind {
            Kind::Basic => format!("ERROR: Protocol error: line exceeds {} bytes", CAP),
            Kind::Optimized => "ERROR: NOAUTH Authentication required.".to_string(),
        };
        let (_dir, port) = start(kind, |config| config.password = Some(Password::new(PASSWORD))).await;

        // Refused as soon as it is too long, without waiting for the end of
        // the line.
        let mut client = Client::connect(port).await;
        client.send(&vec![b'x'; CAP + 2]).await;
        assert_eq!(client.read_line().await.as_deref(), Some(refusal.as_str()), "{:?}: no terminator", kind);
        assert_eq!(client.read_line().await, None, "{:?}: the connection stays open", kind);

        let mut client = Client::connect(port).await;
        let mut line = vec![b'x'; CAP + 1];
        line.push(b'\n');
        client.send(&line).await;
        assert_eq!(client.read_line().await.as_deref(), Some(refusal.as_str()), "{:?}: with terminator", kind);
        assert_eq!(client.read_line().await, None, "{:?}: the connection stays open", kind);

        // A line of exactly the cap is read, and then refused for what it is.
        let mut client = Client::connect(port).await;
        let mut line = vec![b'x'; CAP];
        line.push(b'\n');
        client.send(&line).await;
        assert_eq!(
            client.read_line().await.as_deref(),
            Some("ERROR: NOAUTH Authentication required."),
            "{:?}: a line at the cap",
            kind
        );

        // After AUTH the configured limit applies.
        assert_eq!(client.command(&format!("AUTH {}", PASSWORD)).await, "OK", "{:?}", kind);
        let big = "v".repeat(4 * CAP);
        assert_eq!(client.command(&format!("SET big {}", big)).await, "OK", "{:?}: a long line after AUTH", kind);
        assert_eq!(client.command("GET big").await, big, "{:?}", kind);
    }
}

/// Without a password there is nobody to authenticate, and the cap does
/// not apply.
#[tokio::test]
async fn lines_are_not_capped_without_a_password() {
    for kind in KINDS {
        let (_dir, port) = start(kind, |_| {}).await;
        let mut client = Client::connect(port).await;
        let big = "v".repeat(64 * 1024);
        assert_eq!(client.command(&format!("SET big {}", big)).await, "OK", "{:?}", kind);
        assert_eq!(client.command("GET big").await.len(), 64 * 1024, "{:?}", kind);
    }
}

/// The connection is closed at the fifth failed `AUTH` in a row. A
/// successful one starts the count again; it used to be closed at the fifth
/// failure of its lifetime.
#[tokio::test]
async fn a_successful_auth_resets_the_count_of_failed_attempts() {
    const WRONGPASS: &str = "ERROR: WRONGPASS invalid username-password pair or user is disabled.";
    for kind in KINDS {
        let (_dir, port) = start(kind, |config| config.password = Some(Password::new(PASSWORD))).await;
        let mut client = Client::connect(port).await;
        for _ in 0..3 {
            for _ in 0..4 {
                assert_eq!(client.command("AUTH wrong").await, WRONGPASS, "{:?}", kind);
            }
            assert_eq!(client.command(&format!("AUTH {}", PASSWORD)).await, "OK", "{:?}", kind);
            assert_eq!(client.command("PING").await, "PONG", "{:?}", kind);
        }
        // Five in a row still close it, authenticated or not.
        for _ in 0..5 {
            assert_eq!(client.command("AUTH wrong").await, WRONGPASS, "{:?}", kind);
        }
        assert_eq!(client.read_line().await, None, "{:?}: open after five failures in a row", kind);
    }
}

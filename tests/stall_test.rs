//! One connection's command that blocks its thread must not delay the
//! other connections.
//!
//! Commands run on the async runtime's worker threads, and a storage call
//! can block one: an unsynced write waits in the operating system while the
//! disk is busy (over a second has been measured on macOS). Before the
//! server had its watch thread, every other connection then waited as long,
//! `PING` included, although the other worker threads were idle: the
//! blocked thread was the one that had been polling the sockets.
//!
//! The storage here blocks on purpose, for much longer than the latency the
//! test allows, so the outcome does not depend on the speed of the disk.

use async_trait::async_trait;
use diskdb::data_types::DataType;
use diskdb::storage::rocksdb_storage::RocksDBStorage;
use diskdb::storage::Storage;
use diskdb::{Config, OptimizedServer, Result, Server};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// How long a write to [`BLOCKING_KEY`] blocks its thread.
const BLOCK: Duration = Duration::from_millis(500);
/// The longest another connection may wait for a reply meanwhile. The
/// watch thread acts within about a millisecond; this leaves room for a
/// loaded machine and is still far below `BLOCK`.
const MAX_LATENCY: Duration = Duration::from_millis(150);
const BLOCKING_KEY: &str = "blocks";
const ROUNDS: usize = 4;

/// Storage whose `set` of [`BLOCKING_KEY`] blocks the calling thread, as a
/// write does when the operating system holds it back.
struct BlockingStorage {
    inner: RocksDBStorage,
    blocked: Arc<AtomicUsize>,
}

#[async_trait]
impl Storage for BlockingStorage {
    async fn get(&self, key: &str) -> Result<Option<DataType>> {
        self.inner.get(key).await
    }
    async fn set(&self, key: &str, value: DataType) -> Result<()> {
        if key == BLOCKING_KEY {
            self.blocked.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(BLOCK);
        }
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
}

/// A blocking client on a thread of its own, so that nothing of the
/// measurement runs on the server's runtime.
struct Client {
    reader: BufReader<TcpStream>,
}

impl Client {
    fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        Self { reader: BufReader::new(stream) }
    }

    fn send(&mut self, command: &str) {
        self.reader.get_mut().write_all(format!("{}\n", command).as_bytes()).unwrap();
    }

    fn reply(&mut self) -> String {
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        line.trim_end().to_string()
    }

    fn command(&mut self, command: &str) -> String {
        self.send(command);
        self.reply()
    }
}

/// While one connection's `SET` blocks its worker thread for `BLOCK`, two
/// other connections keep sending `PING`, `GET` and `SET`. Returns the
/// longest any of their replies took, over `ROUNDS` blocked writes.
fn longest_wait_while_a_write_blocks(port: u16, blocked: &AtomicUsize) -> Duration {
    let mut blocker = Client::connect(port);
    let mut others = [Client::connect(port), Client::connect(port)];
    assert_eq!(others[0].command("SET other value"), "OK");

    let mut longest = Duration::ZERO;
    for round in 0..ROUNDS {
        // Let the server go idle, as it is between requests in real use.
        std::thread::sleep(Duration::from_millis(30));
        blocker.send(&format!("SET {} {}", BLOCKING_KEY, round));
        while blocked.load(Ordering::SeqCst) <= round {
            std::thread::sleep(Duration::from_millis(1));
        }
        let blocked_at = Instant::now();
        // The write is now blocking a worker thread.
        while blocked_at.elapsed() < BLOCK - Duration::from_millis(100) {
            for (index, (command, expected)) in
                [("PING", "PONG"), ("GET other", "value"), ("SET mine 1", "OK")].into_iter().enumerate()
            {
                let sent = Instant::now();
                assert_eq!(others[index % 2].command(command), expected);
                longest = longest.max(sent.elapsed());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(blocker.reply(), "OK", "the blocked write is answered in the end");
        assert!(blocked_at.elapsed() >= BLOCK - Duration::from_millis(20), "the write did not block");
    }
    longest
}

async fn serve(optimized: bool) -> (TempDir, u16, Arc<AtomicUsize>) {
    let dir = TempDir::new().unwrap();
    let config = Config { server_port: 0, database_path: dir.path().join("db"), ..Config::default() };
    let blocked = Arc::new(AtomicUsize::new(0));
    let storage: Arc<dyn Storage> =
        Arc::new(BlockingStorage { inner: RocksDBStorage::new(&config.database_path).unwrap(), blocked: blocked.clone() });
    let port = if optimized {
        let bound = OptimizedServer::new(config, storage).unwrap().bind().await.unwrap();
        let port = bound.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = bound.serve().await;
        });
        port
    } else {
        let bound = Server::new(config, storage).unwrap().bind().await.unwrap();
        let port = bound.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = bound.serve().await;
        });
        port
    };
    (dir, port, blocked)
}

async fn a_blocked_write_does_not_delay_other_connections(optimized: bool) {
    let (_dir, port, blocked) = serve(optimized).await;
    let longest = tokio::task::spawn_blocking(move || longest_wait_while_a_write_blocks(port, &blocked)).await.unwrap();
    println!("longest wait of another connection while a write blocked for {:?}: {:?}", BLOCK, longest);
    assert!(
        longest < MAX_LATENCY,
        "while one connection's write blocked its thread for {:?}, another connection waited {:?} for a reply",
        BLOCK,
        longest
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_write_does_not_delay_other_connections_of_the_server() {
    a_blocked_write_does_not_delay_other_connections(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_write_does_not_delay_other_connections_of_the_optimized_server() {
    a_blocked_write_does_not_delay_other_connections(true).await;
}

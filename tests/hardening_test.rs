//! Tests for the request-size limit, idle timeout, bind address, backups and
//! RocksDB tuning.

use diskdb::commands::CommandExecutor;
use diskdb::data_types::DataType;
use diskdb::protocol::{Request, Response};
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::Storage;
use diskdb::{Config, OptimizedServer, Server};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

const IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
enum Kind {
    Basic,
    Optimized,
}

/// Start a server of the given kind on a port assigned by the operating
/// system. The listener is bound before this returns.
async fn start(kind: Kind, configure: impl FnOnce(&mut Config)) -> (TempDir, u16) {
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        server_port: 0,
        database_path: dir.path().join("db"),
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
    (dir, port)
}

struct Client {
    stream: BufReader<TcpStream>,
}

impl Client {
    async fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        Self { stream: BufReader::new(stream) }
    }

    async fn send(&mut self, data: &[u8]) {
        self.stream.get_mut().write_all(data).await.unwrap();
    }

    /// Read one reply line; `None` means the server closed the connection.
    async fn read_line(&mut self) -> Option<String> {
        let mut line = String::new();
        let n = timeout(IO_TIMEOUT, self.stream.read_line(&mut line))
            .await
            .expect("timed out waiting for a reply")
            .unwrap_or(0);
        (n > 0).then(|| line.trim_end().to_string())
    }

    async fn command(&mut self, cmd: &str) -> String {
        self.send(format!("{}\n", cmd).as_bytes()).await;
        self.read_line().await.expect("server closed the connection")
    }

    /// True once the server has closed the connection.
    async fn is_closed(&mut self) -> bool {
        let mut rest = Vec::new();
        matches!(
            timeout(IO_TIMEOUT, self.stream.read_to_end(&mut rest)).await,
            Ok(Ok(_)) | Ok(Err(_))
        ) && rest.is_empty()
    }
}

fn storage_at(path: &Path) -> Arc<RocksDBStorage> {
    Arc::new(RocksDBStorage::new(path).unwrap())
}

async fn run(executor: &CommandExecutor, cmd: &str) -> Response {
    match Request::parse(cmd) {
        Ok(request) => match executor.execute(request).await {
            Ok(response) => response,
            Err(e) => Response::Error(e.to_string()),
        },
        Err(e) => Response::Error(e.to_string()),
    }
}

fn text(response: Response) -> String {
    match response {
        Response::String(Some(s)) => s,
        other => panic!("expected a string reply, got {:?}", other),
    }
}

// ---------------------------------------------------------------------------
// Request line limit
// ---------------------------------------------------------------------------

async fn check_line_limit(kind: Kind) {
    let (_dir, port) = start(kind, |c| c.max_line_bytes = 1024).await;

    // A line exactly at the limit is accepted.
    let mut client = Client::connect(port).await;
    let prefix = "SET k ";
    let at_limit = format!("{}{}", prefix, "v".repeat(1024 - prefix.len()));
    assert_eq!(at_limit.len(), 1024);
    assert_eq!(client.command(&at_limit).await, "OK");

    // One byte more is rejected and the connection is closed.
    let reply = client.command(&format!("{}v", at_limit)).await;
    assert_eq!(reply, "ERROR: Protocol error: line exceeds 1024 bytes");
    assert!(client.is_closed().await, "connection stayed open after an over-long line");

    // A line with no newline at all is rejected without waiting for one.
    let mut flood = Client::connect(port).await;
    flood.send(&vec![b'x'; 64 * 1024]).await;
    assert_eq!(
        flood.read_line().await.as_deref(),
        Some("ERROR: Protocol error: line exceeds 1024 bytes")
    );

    // The rejected commands did not run, and the server still serves others.
    let mut other = Client::connect(port).await;
    assert_eq!(other.command("GET k").await.len(), 1024 - prefix.len());
    assert_eq!(other.command("PING").await, "PONG");
}

#[tokio::test]
async fn basic_server_rejects_over_long_lines() {
    check_line_limit(Kind::Basic).await;
}

#[tokio::test]
async fn optimized_server_rejects_over_long_lines() {
    check_line_limit(Kind::Optimized).await;
}

#[tokio::test]
async fn optimized_server_answers_queued_requests_before_rejecting() {
    let (_dir, port) = start(Kind::Optimized, |c| c.max_line_bytes = 64).await;
    let mut client = Client::connect(port).await;

    let mut batch = b"SET a 1\nGET a\n".to_vec();
    batch.extend_from_slice(&[b'x'; 500]);
    batch.push(b'\n');
    client.send(&batch).await;

    assert_eq!(client.read_line().await.as_deref(), Some("OK"));
    assert_eq!(client.read_line().await.as_deref(), Some("1"));
    assert_eq!(
        client.read_line().await.as_deref(),
        Some("ERROR: Protocol error: line exceeds 64 bytes")
    );
}

#[tokio::test]
async fn default_limit_allows_large_values() {
    let (_dir, port) = start(Kind::Basic, |_| {}).await;
    let mut client = Client::connect(port).await;
    let value = "v".repeat(500_000);
    assert_eq!(client.command(&format!("SET big {}", value)).await, "OK");
    assert_eq!(client.command("GET big").await, value);
}

async fn check_invalid_utf8(kind: Kind) {
    let (_dir, port) = start(kind, |_| {}).await;
    let mut client = Client::connect(port).await;
    client.send(b"SET k \xff\xfe\n").await;
    let reply = client.read_line().await.expect("connection closed on invalid UTF-8");
    assert!(reply.starts_with("ERROR:") && reply.contains("UTF-8"), "unexpected reply: {}", reply);
    // The connection stays usable.
    assert_eq!(client.command("PING").await, "PONG");
}

#[tokio::test]
async fn invalid_utf8_gets_an_error_reply() {
    check_invalid_utf8(Kind::Basic).await;
    check_invalid_utf8(Kind::Optimized).await;
}

// ---------------------------------------------------------------------------
// Idle timeout
// ---------------------------------------------------------------------------

async fn check_idle_timeout(kind: Kind) {
    let (_dir, port) = start(kind, |c| c.idle_timeout_secs = 1).await;
    let mut client = Client::connect(port).await;
    assert_eq!(client.command("PING").await, "PONG");
    // Send nothing; the server closes the connection after about a second.
    assert!(client.is_closed().await, "idle connection was not closed");
}

#[tokio::test]
async fn idle_connections_are_closed_when_a_timeout_is_set() {
    check_idle_timeout(Kind::Basic).await;
    check_idle_timeout(Kind::Optimized).await;
}

#[tokio::test]
async fn basic_server_has_no_idle_timeout_by_default() {
    let (_dir, port) = start(Kind::Basic, |_| {}).await;
    let mut client = Client::connect(port).await;
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(client.command("PING").await, "PONG");
}

// ---------------------------------------------------------------------------
// Bind address
// ---------------------------------------------------------------------------

/// This machine's address on its default network interface, if it has one.
fn external_ip() -> Option<std::net::IpAddr> {
    // Connecting a UDP socket sends nothing; it only selects a route.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

#[test]
fn default_bind_address_is_loopback() {
    let config = Config::default();
    assert_eq!(config.bind_address, "127.0.0.1");
    assert!(config.listen_addr().unwrap().ip().is_loopback());
}

#[tokio::test]
async fn invalid_bind_address_is_a_startup_error() {
    for kind in [Kind::Basic, Kind::Optimized] {
        let dir = TempDir::new().unwrap();
        let config = Config {
            bind_address: "not-an-address".to_string(),
            server_port: 0,
            database_path: dir.path().join("db"),
            ..Config::default()
        };
        let storage = storage_at(&config.database_path);
        let result = match kind {
            Kind::Basic => Server::new(config, storage).unwrap().start().await,
            Kind::Optimized => OptimizedServer::new(config, storage).unwrap().start().await,
        };
        let err = result.expect_err("server started with an invalid bind address");
        assert!(err.to_string().contains("Invalid bind address"), "unexpected error: {}", err);
    }
}

#[tokio::test]
async fn default_server_is_not_reachable_from_other_interfaces() {
    let Some(ip) = external_ip() else {
        eprintln!("skipping: this machine has no non-loopback address");
        return;
    };
    for kind in [Kind::Basic, Kind::Optimized] {
        let (_dir, port) = start(kind, |_| {}).await;
        let attempt = timeout(Duration::from_secs(2), TcpStream::connect((ip, port))).await;
        assert!(
            !matches!(attempt, Ok(Ok(_))),
            "server bound to loopback accepted a connection on {}",
            ip
        );
    }
}

#[tokio::test]
async fn binding_all_interfaces_is_opt_in() {
    let Some(ip) = external_ip() else {
        eprintln!("skipping: this machine has no non-loopback address");
        return;
    };
    // Protected mode refuses a non-loopback bind without a password.
    let (_dir, port) = start(Kind::Basic, |c| {
        c.bind_address = "0.0.0.0".to_string();
        c.password = Some("hardening-test-password".into());
    })
    .await;
    let stream = timeout(IO_TIMEOUT, TcpStream::connect((ip, port)))
        .await
        .expect("connect timed out")
        .expect("server bound to 0.0.0.0 refused a connection on the external address");
    let mut client = Client { stream: BufReader::new(stream) };
    assert_eq!(client.command("AUTH hardening-test-password").await, "OK");
    assert_eq!(client.command("PING").await, "PONG");
}

// ---------------------------------------------------------------------------
// Backups
// ---------------------------------------------------------------------------

#[tokio::test]
async fn backup_is_a_consistent_snapshot_that_can_be_opened() {
    let dir = TempDir::new().unwrap();
    let storage = storage_at(&dir.path().join("db"));
    let executor = CommandExecutor::new(storage.clone());

    run(&executor, "SET name before").await;
    run(&executor, "RPUSH jobs a b c").await;

    let path = text(run(&executor, "BACKUP snap1").await);
    assert_eq!(Path::new(&path), dir.path().join("db-backups").join("snap1"));

    // Changes made after the backup must not appear in it.
    run(&executor, "SET name after").await;
    run(&executor, "SET later 1").await;

    let backup = storage_at(Path::new(&path));
    assert_eq!(backup.get("name").await.unwrap(), Some(DataType::String("before".to_string())));
    assert_eq!(
        backup.get("jobs").await.unwrap(),
        Some(DataType::List(vec!["a".to_string(), "b".to_string(), "c".to_string()]))
    );
    assert_eq!(backup.get("later").await.unwrap(), None);

    // The live database is unaffected.
    assert_eq!(text(run(&executor, "GET name").await), "after");
}

#[tokio::test]
async fn backup_without_a_name_picks_one() {
    let dir = TempDir::new().unwrap();
    let executor = CommandExecutor::new(storage_at(&dir.path().join("db")));
    run(&executor, "SET k v").await;

    let path = text(run(&executor, "BACKUP").await);
    let path = Path::new(&path);
    assert_eq!(path.parent().unwrap(), dir.path().join("db-backups"));
    assert!(path.file_name().unwrap().to_str().unwrap().starts_with("backup-"));
    assert!(path.is_dir());
}

#[tokio::test]
async fn backup_refuses_to_overwrite_an_existing_backup() {
    let dir = TempDir::new().unwrap();
    let executor = CommandExecutor::new(storage_at(&dir.path().join("db")));

    text(run(&executor, "BACKUP nightly").await);
    let second = run(&executor, "BACKUP nightly").await;
    assert_eq!(second, Response::Error("Backup 'nightly' already exists".to_string()));
}

#[tokio::test]
async fn backup_names_cannot_escape_the_backup_directory() {
    let dir = TempDir::new().unwrap();
    let executor = CommandExecutor::new(storage_at(&dir.path().join("db")));

    let too_long = "a".repeat(65);
    for name in ["../escape", "..", ".hidden", "a/b", "/tmp/abs", "a\\b", too_long.as_str()] {
        let reply = run(&executor, &format!("BACKUP {}", name)).await;
        assert!(
            matches!(&reply, Response::Error(msg) if msg.contains("Invalid backup name")),
            "name {:?} was not rejected: {:?}",
            name,
            reply
        );
    }

    // Nothing was written: only the database directory exists.
    let entries: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(entries, vec!["db".to_string()]);

    assert!(matches!(run(&executor, "BACKUP a b").await, Response::Error(_)));
}

#[tokio::test]
async fn backup_directory_is_configurable() {
    let dir = TempDir::new().unwrap();
    let options = StorageOptions {
        backup_dir: Some(dir.path().join("elsewhere")),
        ..StorageOptions::default()
    };
    let storage = Arc::new(RocksDBStorage::with_options(dir.path().join("db"), &options).unwrap());
    let executor = CommandExecutor::new(storage);

    let path = text(run(&executor, "BACKUP snap").await);
    assert_eq!(Path::new(&path), dir.path().join("elsewhere").join("snap"));
}

#[tokio::test]
async fn backup_works_over_the_wire() {
    let (dir, port) = start(Kind::Basic, |_| {}).await;
    let mut client = Client::connect(port).await;
    assert_eq!(client.command("SET k v").await, "OK");
    let path = client.command("BACKUP wire").await;
    assert_eq!(Path::new(&path), dir.path().join("db-backups").join("wire"));
    assert!(Path::new(&path).is_dir());
}

// ---------------------------------------------------------------------------
// RocksDB tuning
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tuned_storage_round_trips_and_survives_reopen() {
    let dir = TempDir::new().unwrap();
    let options = StorageOptions {
        block_cache_bytes: 1024 * 1024,
        background_threads: 2,
        backup_dir: None,
        ..StorageOptions::default()
    };

    {
        let storage = RocksDBStorage::with_options(dir.path(), &options).unwrap();
        for i in 0..2000 {
            storage.set(&format!("key{}", i), DataType::String(format!("value{}", i))).await.unwrap();
        }
    }

    let storage = RocksDBStorage::with_options(dir.path(), &options).unwrap();
    for i in (0..2000).step_by(97) {
        assert_eq!(
            storage.get(&format!("key{}", i)).await.unwrap(),
            Some(DataType::String(format!("value{}", i)))
        );
    }
    assert_eq!(storage.get("missing").await.unwrap(), None);
    assert!(!storage.exists("key2000").await.unwrap());
}

#[tokio::test]
async fn database_written_with_default_rocksdb_options_is_still_readable() {
    let dir = TempDir::new().unwrap();

    // What earlier versions of DiskDB did: plain default options.
    {
        let mut opts = rocksdb::Options::default();
        opts.create_if_missing(true);
        let db = rocksdb::DB::open(&opts, dir.path()).unwrap();
        for i in 0..500 {
            let value = bincode::serialize(&DataType::String(format!("old{}", i))).unwrap();
            db.put(format!("key{}", i).as_bytes(), value).unwrap();
        }
        db.flush().unwrap();
    }

    let storage = RocksDBStorage::new(dir.path()).unwrap();
    assert_eq!(storage.get("key0").await.unwrap(), Some(DataType::String("old0".to_string())));
    assert_eq!(storage.get("key499").await.unwrap(), Some(DataType::String("old499".to_string())));

    // New writes land next to the old data.
    storage.set("new", DataType::String("value".to_string())).await.unwrap();
    assert_eq!(storage.get("new").await.unwrap(), Some(DataType::String("value".to_string())));
    assert_eq!(storage.get("key250").await.unwrap(), Some(DataType::String("old250".to_string())));
}

// ---------------------------------------------------------------------------
// Concurrent backups
// ---------------------------------------------------------------------------

/// The names in the backup directory, sorted.
fn backup_names(db: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(db.with_file_name("db-backups"))
        .map(|entries| entries.map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// Many clients asking for the same backup name at once: exactly one gets
/// the backup, the others are told that it exists, and the backup is whole.
///
/// All of them used to fail with RocksDB errors such as "No such file or
/// directory: while link file to .../same.tmp/000009.sst", because the
/// checkpoints emptied each other's staging directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_backups_to_one_name_give_exactly_one_backup() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("db");
    let executor = Arc::new(CommandExecutor::new(storage_at(&db)));
    for i in 0..200 {
        run(&executor, &format!("SET key:{} value-{}", i, i)).await;
        run(&executor, &format!("RPUSH list:{} a b c", i % 7)).await;
    }

    for trial in 0..5 {
        let name = format!("same-{}", trial);
        let tasks: Vec<_> = (0..20)
            .map(|_| {
                let executor = executor.clone();
                let command = format!("BACKUP {}", name);
                tokio::spawn(async move { run(&executor, &command).await })
            })
            .collect();
        let mut paths = Vec::new();
        for task in tasks {
            match task.await.unwrap() {
                Response::String(Some(path)) => paths.push(path),
                Response::Error(message) => {
                    assert_eq!(message, format!("Backup '{}' already exists", name), "trial {}", trial)
                }
                other => panic!("unexpected reply {:?}", other),
            }
        }
        assert_eq!(paths.len(), 1, "trial {}: exactly one BACKUP {} must succeed, got {:?}", trial, name, paths);
        assert_eq!(Path::new(&paths[0]), dir.path().join("db-backups").join(&name));

        let backup = storage_at(Path::new(&paths[0]));
        assert_eq!(backup.get("key:199").await.unwrap(), Some(DataType::String("value-199".to_string())));
        assert!(backup.check().unwrap().map_or(true, |report| report.is_clean()), "trial {}: the backup is damaged", trial);
    }
    // Nothing but the five backups: no staging directory is left behind.
    assert_eq!(backup_names(&db), ["same-0", "same-1", "same-2", "same-3", "same-4"]);
}

/// Unnamed backups requested at the same moment each get a backup of their
/// own. Only one of them used to succeed: the name is made from the time
/// in milliseconds, and they all got the same one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_unnamed_backups_each_get_their_own() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("db");
    let executor = Arc::new(CommandExecutor::new(storage_at(&db)));
    run(&executor, "SET k v").await;

    let tasks: Vec<_> = (0..12)
        .map(|_| {
            let executor = executor.clone();
            tokio::spawn(async move { run(&executor, "BACKUP").await })
        })
        .collect();
    let mut paths = Vec::new();
    for task in tasks {
        paths.push(text(task.await.unwrap()));
    }
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), 12, "every unnamed backup must get its own directory: {:?}", paths);
    for path in &paths {
        let path = Path::new(path);
        assert!(path.file_name().unwrap().to_str().unwrap().starts_with("backup-"));
        let backup = storage_at(path);
        assert_eq!(backup.get("k").await.unwrap(), Some(DataType::String("v".to_string())));
    }
    assert_eq!(backup_names(&db).len(), 12, "{:?}", backup_names(&db));
}

/// RocksDB builds the backup `x` in the directory `x.tmp`, which it empties
/// first. A backup could be named `x.tmp`, and `BACKUP x` then destroyed it.
#[tokio::test]
async fn a_backup_name_cannot_collide_with_a_staging_directory() {
    let dir = TempDir::new().unwrap();
    let executor = CommandExecutor::new(storage_at(&dir.path().join("db")));
    run(&executor, "SET k v").await;

    for name in ["x.tmp", "x.TMP", "a.b.tmp"] {
        let reply = run(&executor, &format!("BACKUP {}", name)).await;
        assert!(
            matches!(&reply, Response::Error(message) if message.contains("Invalid backup name")),
            "BACKUP {} should be refused, got {:?}",
            name,
            reply
        );
    }
    // Names that merely contain it are fine.
    text(run(&executor, "BACKUP x.tmp.1").await);
    text(run(&executor, "BACKUP tmp").await);
    assert_eq!(backup_names(&dir.path().join("db")), ["tmp", "x.tmp.1"]);
}

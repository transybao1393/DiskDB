//! Tests for the write sync policy (`DISKDB_SYNC`) and `Storage::flush`.

use diskdb::config::SyncMode;
use diskdb::data_types::DataType;
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::Storage;
use diskdb::Config;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod common;

const MODES: [SyncMode; 3] = [SyncMode::Always, SyncMode::EverySec, SyncMode::No];

/// Upper bound for anything that should happen promptly. It is only reached
/// when something is broken, so it is generous for slow CI machines.
const DEADLINE: Duration = Duration::from_secs(60);

/// Both storage formats: they write through different code, and every
/// storage test below runs on a database of each.
const FORMATS: [u32; 2] = [1, 2];

fn options_in(format: u32, mode: SyncMode) -> StorageOptions {
    StorageOptions { sync_mode: mode, new_database_format: format, ..StorageOptions::default() }
}

fn string(value: &str) -> DataType {
    DataType::String(value.to_string())
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[test]
fn sync_mode_parses_case_insensitively() {
    assert_eq!("always".parse::<SyncMode>().unwrap(), SyncMode::Always);
    assert_eq!("EverySec".parse::<SyncMode>().unwrap(), SyncMode::EverySec);
    assert_eq!("NO".parse::<SyncMode>().unwrap(), SyncMode::No);

    let err = "sometimes".parse::<SyncMode>().unwrap_err().to_string();
    for expected in ["sometimes", "always", "everysec", "no"] {
        assert!(err.contains(expected), "{:?} should mention {:?}", err, expected);
    }
}

#[test]
fn default_sync_mode_is_everysec() {
    assert_eq!(SyncMode::default(), SyncMode::EverySec);
    assert_eq!(Config::default().sync_mode, SyncMode::EverySec);
    assert_eq!(StorageOptions::default().sync_mode, SyncMode::EverySec);

    let dir = TempDir::new().unwrap();
    let storage = RocksDBStorage::new(dir.path()).unwrap();
    assert_eq!(storage.sync_mode(), SyncMode::EverySec);
}

#[test]
fn storage_options_take_the_sync_mode_from_config() {
    for mode in MODES {
        let config = Config { sync_mode: mode, ..Config::default() };
        assert_eq!(StorageOptions::from(&config).sync_mode, mode);
    }
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn each_mode_round_trips_and_survives_reopen() {
    for format in FORMATS {
        each_mode_round_trips_and_survives_reopen_in(format).await;
    }
}

async fn each_mode_round_trips_and_survives_reopen_in(format: u32) {
    for mode in MODES {
        let dir = TempDir::new().unwrap();
        {
            let storage = RocksDBStorage::with_options(dir.path(), &options_in(format, mode)).unwrap();
            assert_eq!(storage.sync_mode(), mode);

            for i in 0..20 {
                storage.set(&format!("key{}", i), string(&format!("value{}", i))).await.unwrap();
            }
            storage.set("gone", string("x")).await.unwrap();
            storage.set("gone_a", string("x")).await.unwrap();
            storage.set("gone_b", string("x")).await.unwrap();

            assert!(storage.delete("gone").await.unwrap());
            assert!(!storage.delete("gone").await.unwrap());
            let batch = vec!["gone_a".to_string(), "gone_b".to_string(), "never".to_string()];
            assert_eq!(storage.delete_multiple(&batch).await.unwrap(), 2);

            assert_eq!(storage.get_string("key7").await.unwrap().as_deref(), Some("value7"));
        }

        // Reopen in a different mode: the mode is a property of the open
        // database, not of the files.
        let storage = RocksDBStorage::with_options(dir.path(), &options_in(format, SyncMode::No)).unwrap();
        for i in 0..20 {
            assert_eq!(
                storage.get_string(&format!("key{}", i)).await.unwrap(),
                Some(format!("value{}", i)),
                "format {} mode {}",
                format,
                mode
            );
        }
        for key in ["gone", "gone_a", "gone_b"] {
            assert!(!storage.exists(key).await.unwrap(), "format {} mode {}: {} should be deleted", format, mode, key);
        }
    }
}

/// Synced writes run on the blocking pool; they must work from a
/// multi-threaded runtime with several writers at once as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn always_mode_handles_concurrent_writers() {
    for format in FORMATS {
        always_mode_handles_concurrent_writers_in(format).await;
    }
}

async fn always_mode_handles_concurrent_writers_in(format: u32) {
    let dir = TempDir::new().unwrap();
    let storage =
        std::sync::Arc::new(RocksDBStorage::with_options(dir.path(), &options_in(format, SyncMode::Always)).unwrap());

    let mut tasks = Vec::new();
    for writer in 0..4 {
        let storage = storage.clone();
        tasks.push(tokio::spawn(async move {
            for i in 0..10 {
                storage.set(&format!("w{}:{}", writer, i), string("v")).await.unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }

    for writer in 0..4 {
        for i in 0..10 {
            assert!(storage.exists(&format!("w{}:{}", writer, i)).await.unwrap());
        }
    }
}

#[tokio::test]
async fn flush_persists_data_in_every_mode() {
    for format in FORMATS {
        flush_persists_data_in_every_mode_in(format).await;
    }
}

async fn flush_persists_data_in_every_mode_in(format: u32) {
    for mode in MODES {
        let dir = TempDir::new().unwrap();
        {
            let storage = RocksDBStorage::with_options(dir.path(), &options_in(format, mode)).unwrap();
            // Flushing an empty database is fine.
            storage.flush().await.unwrap();

            storage.set("a", string("1")).await.unwrap();
            storage.set("b", string("2")).await.unwrap();
            storage.flush().await.unwrap();

            // The memtable was written out as a table file.
            let has_sst = std::fs::read_dir(dir.path())
                .unwrap()
                .any(|entry| entry.unwrap().path().extension().is_some_and(|ext| ext == "sst"));
            assert!(has_sst, "format {} mode {}: flush should write an SST file", format, mode);

            // The database stays usable after a flush.
            storage.set("c", string("3")).await.unwrap();
            storage.flush().await.unwrap();
            storage.flush().await.unwrap();
        }

        let storage = RocksDBStorage::with_options(dir.path(), &options_in(format, mode)).unwrap();
        for (key, value) in [("a", "1"), ("b", "2"), ("c", "3")] {
            assert_eq!(storage.get_string(key).await.unwrap().as_deref(), Some(value), "format {} mode {}", format, mode);
        }
    }
}

// ---------------------------------------------------------------------------
// Background flusher
// ---------------------------------------------------------------------------

/// Poll until `done` returns true. The deadline only matters on failure.
async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < DEADLINE, "timed out waiting for {}", what);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn everysec_flusher_syncs_after_writes() {
    for format in FORMATS {
        everysec_flusher_syncs_after_writes_in(format).await;
    }
}

async fn everysec_flusher_syncs_after_writes_in(format: u32) {
    let dir = TempDir::new().unwrap();
    let opts = StorageOptions {
        sync_mode: SyncMode::EverySec,
        sync_interval: Duration::from_millis(10),
        new_database_format: format,
        ..StorageOptions::default()
    };
    let storage = RocksDBStorage::with_options(dir.path(), &opts).unwrap();
    let probe = storage.wal_flusher_probe();
    assert!(probe.is_running());

    storage.set("k1", string("v")).await.unwrap();
    wait_for("the first WAL sync", || probe.sync_count() >= 1).await;

    // A later write is picked up by a later sync.
    let before = probe.sync_count();
    storage.set("k2", string("v")).await.unwrap();
    wait_for("a second WAL sync", || probe.sync_count() > before).await;
}

#[tokio::test]
async fn everysec_flusher_stops_when_storage_is_dropped() {
    for format in FORMATS {
        everysec_flusher_stops_when_storage_is_dropped_in(format).await;
    }
}

async fn everysec_flusher_stops_when_storage_is_dropped_in(format: u32) {
    let dir = TempDir::new().unwrap();
    // An interval far longer than the test: drop must wake the flusher
    // rather than wait for the next tick.
    let opts = StorageOptions {
        sync_mode: SyncMode::EverySec,
        sync_interval: Duration::from_secs(3600),
        new_database_format: format,
        ..StorageOptions::default()
    };
    let storage = RocksDBStorage::with_options(dir.path(), &opts).unwrap();
    let probe = storage.wal_flusher_probe();
    assert!(probe.is_running());
    assert_eq!(probe.sync_count(), 0);

    storage.set("k", string("v")).await.unwrap();
    drop(storage);

    // Drop joins the flusher, so this holds as soon as drop returns.
    assert!(!probe.is_running());
    // The unsynced write was synced on the way out.
    assert_eq!(probe.sync_count(), 1);

    // Nothing holds the database open: it can be opened again at once.
    let storage = RocksDBStorage::with_options(dir.path(), &opts).unwrap();
    assert_eq!(storage.get_string("k").await.unwrap().as_deref(), Some("v"));
}

#[tokio::test]
async fn everysec_flusher_skips_the_final_sync_when_nothing_was_written() {
    for format in FORMATS {
        everysec_flusher_skips_the_final_sync_when_nothing_was_written_in(format).await;
    }
}

async fn everysec_flusher_skips_the_final_sync_when_nothing_was_written_in(format: u32) {
    let dir = TempDir::new().unwrap();
    let opts = StorageOptions {
        sync_mode: SyncMode::EverySec,
        sync_interval: Duration::from_secs(3600),
        new_database_format: format,
        ..StorageOptions::default()
    };
    let storage = RocksDBStorage::with_options(dir.path(), &opts).unwrap();
    let probe = storage.wal_flusher_probe();
    assert_eq!(storage.get_string("missing").await.unwrap(), None);
    drop(storage);

    assert!(!probe.is_running());
    assert_eq!(probe.sync_count(), 0);
}

#[tokio::test]
async fn other_modes_start_no_flusher() {
    for format in FORMATS {
        other_modes_start_no_flusher_in(format).await;
    }
}

async fn other_modes_start_no_flusher_in(format: u32) {
    for mode in [SyncMode::Always, SyncMode::No] {
        let dir = TempDir::new().unwrap();
        let storage = RocksDBStorage::with_options(dir.path(), &options_in(format, mode)).unwrap();
        let probe = storage.wal_flusher_probe();
        assert!(!probe.is_running(), "format {} mode {}", format, mode);
        storage.set("k", string("v")).await.unwrap();
        drop(storage);
        assert_eq!(probe.sync_count(), 0, "format {} mode {}", format, mode);
    }
}

// ---------------------------------------------------------------------------
// The server binary
// ---------------------------------------------------------------------------

/// A running `diskdb` process. It is killed when the value is dropped, so a
/// failing assertion does not leave a server behind.
struct ServerProcess {
    child: Child,
    port: u16,
}

impl ServerProcess {
    /// Start the server on a port assigned by the operating system and wait
    /// until it reports the port, which it does once the listener is bound.
    /// `sync` is the value of `DISKDB_SYNC`; `None` leaves it unset.
    fn start(db_path: &Path, sync: Option<&str>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
        command
            .env("DISKDB_PATH", db_path)
            .env("DISKDB_PORT", "0")
            .env_remove("DISKDB_BIND")
            .env_remove("DISKDB_TCP")
            .env_remove("DISKDB_UNIX_SOCKET")
            .env_remove("DISKDB_UNIX_SOCKET_PERM")
            .env_remove("DISKDB_USE_TLS")
            .env_remove("DISKDB_SYNC")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(sync) = sync {
            command.env("DISKDB_SYNC", sync);
        }
        // Owned by `server` from the start, so the child is killed if waiting
        // for the port panics.
        let mut server = Self { child: command.spawn().unwrap(), port: 0 };
        server.port = common::wait_for_tcp_port(&mut server.child, DEADLINE);
        server
    }

    fn connect(&self) -> WireClient {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        stream.set_nodelay(true).unwrap();
        WireClient { reader: BufReader::new(stream) }
    }

    /// SIGKILL the server: no shutdown code runs.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct WireClient {
    reader: BufReader<TcpStream>,
}

impl WireClient {
    fn command(&mut self, cmd: &str) -> String {
        self.reader.get_mut().write_all(format!("{}\n", cmd).as_bytes()).unwrap();
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).unwrap();
        assert!(n > 0, "server closed the connection after {:?}", cmd);
        line.trim_end().to_string()
    }
}

/// Write keys through a real server, SIGKILL it, restart it on the same data
/// directory and check that every acknowledged key is there.
///
/// This proves process-crash safety and that the mode starts and serves. It
/// says nothing about power loss: a killed process's WAL writes are already
/// in the operating system's page cache, which survives the process in every
/// mode. Only losing the machine distinguishes the modes, and a test cannot
/// do that.
fn acknowledged_writes_survive_sigkill(sync: &str) {
    const KEYS: usize = 200;
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("db");

    let server = ServerProcess::start(&db_path, Some(sync));
    let mut client = server.connect();
    for i in 0..KEYS {
        assert_eq!(client.command(&format!("SET crash:{} value-{}", i, i)), "OK", "SET {}", i);
    }
    server.kill();

    let server = ServerProcess::start(&db_path, Some(sync));
    let mut client = server.connect();
    for i in 0..KEYS {
        assert_eq!(
            client.command(&format!("GET crash:{}", i)),
            format!("value-{}", i),
            "DISKDB_SYNC={}: key {} was acknowledged but is missing after the crash",
            sync,
            i
        );
    }
}

#[test]
fn sigkill_loses_no_acknowledged_write_with_sync_always() {
    acknowledged_writes_survive_sigkill("always");
}

#[test]
fn sigkill_loses_no_acknowledged_write_with_sync_everysec() {
    acknowledged_writes_survive_sigkill("everysec");
}

#[test]
fn sigkill_loses_no_acknowledged_write_with_sync_no() {
    acknowledged_writes_survive_sigkill("no");
}

#[test]
fn server_accepts_sync_mode_in_any_case_and_defaults_when_unset() {
    for sync in [Some("ALWAYS"), Some("EverySec"), None] {
        let dir = TempDir::new().unwrap();
        let server = ServerProcess::start(&dir.path().join("db"), sync);
        let mut client = server.connect();
        assert_eq!(client.command("SET k v"), "OK", "DISKDB_SYNC={:?}", sync);
        assert_eq!(client.command("GET k"), "v", "DISKDB_SYNC={:?}", sync);
    }
}

/// Wait for a process that is expected to exit on its own.
fn wait_for_exit(child: &mut Child) -> ExitStatus {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if start.elapsed() >= DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            panic!("process was still running after {:?}", DEADLINE);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn invalid_sync_mode_is_rejected_at_startup() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("db");
    let mut child = Command::new(env!("CARGO_BIN_EXE_diskdb"))
        .env("DISKDB_PATH", &db_path)
        .env("DISKDB_PORT", "0")
        .env("DISKDB_SYNC", "sometimes")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let status = wait_for_exit(&mut child);
    let mut stderr = String::new();
    child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();

    assert!(!status.success(), "expected a failure exit, got {}", status);
    for expected in ["DISKDB_SYNC", "sometimes", "always", "everysec", "no"] {
        assert!(stderr.contains(expected), "stderr {:?} should mention {:?}", stderr, expected);
    }
    // The value is checked before the database is opened.
    assert!(!db_path.exists(), "no database should be created for an invalid configuration");
}

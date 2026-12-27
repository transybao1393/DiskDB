//! Tests for what happens when the write-ahead log is damaged
//! (`DISKDB_WAL_RECOVERY`, `StorageOptions::wal_recovery`).

use diskdb::config::{SyncMode, WalRecoveryMode};
use diskdb::data_types::DataType;
use diskdb::storage::migrate::check_database;
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::Storage;
use diskdb::{Config, DiskDBError};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;
use tempfile::TempDir;

mod common;

const DEADLINE: Duration = Duration::from_secs(60);
const FORMATS: [u32; 2] = [1, 2];
const KEYS: usize = 300;

fn options(format: u32, wal_recovery: WalRecoveryMode) -> StorageOptions {
    StorageOptions { sync_mode: SyncMode::Always, new_database_format: format, wal_recovery, ..StorageOptions::default() }
}

fn value_of(i: usize) -> String {
    format!("value-{}-{}", i, "x".repeat(40))
}

/// A database whose last `KEYS` writes are in the write-ahead log only:
/// dropping the storage does not flush the memtable.
async fn database_with_a_log(path: &Path, format: u32) {
    {
        let storage = RocksDBStorage::with_options(path, &options(format, WalRecoveryMode::PointInTime)).unwrap();
        storage.set("flushed", DataType::String("before".to_string())).await.unwrap();
        storage.flush().await.unwrap();
    }
    let storage = RocksDBStorage::with_options(path, &options(format, WalRecoveryMode::PointInTime)).unwrap();
    for i in 0..KEYS {
        storage.set(&format!("key{}", i), DataType::String(value_of(i))).await.unwrap();
    }
}

/// The write-ahead log file that holds data.
fn wal_file(path: &Path) -> PathBuf {
    let mut logs: Vec<PathBuf> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|file| file.extension().is_some_and(|extension| extension == "log"))
        .filter(|file| std::fs::metadata(file).unwrap().len() > 0)
        .collect();
    logs.sort();
    assert_eq!(logs.len(), 1, "expected one write-ahead log file with data in {:?}: {:?}", path, logs);
    logs.pop().unwrap()
}

/// Where each physical record of a write-ahead log starts, and the length
/// of the file. The layout is RocksDB's: blocks of 32768 bytes; a record is
/// a checksum (4 bytes), the payload length (2, little-endian), a type (1)
/// and the payload; a block's last bytes are padding if no header fits.
fn record_starts(log: &[u8]) -> Vec<usize> {
    const BLOCK: usize = 32768;
    const HEADER: usize = 7;
    let mut starts = Vec::new();
    let mut at = 0;
    while at + HEADER <= log.len() {
        if BLOCK - at % BLOCK < HEADER {
            at += BLOCK - at % BLOCK;
            continue;
        }
        let len = u16::from_le_bytes([log[at + 4], log[at + 5]]) as usize;
        assert!(matches!(log[at + 6], 1..=4), "an unexpected record type {} at byte {}", log[at + 6], at);
        starts.push(at);
        at += HEADER + len;
    }
    assert_eq!(at, log.len(), "the log does not end at the end of a record");
    starts
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Damage {
    /// One byte in the payload of a record in the middle is inverted.
    FlippedByte,
    /// The file is cut in the middle of a record in the middle.
    CutInsideARecord,
    /// The file is cut inside its last record: a torn tail.
    CutInsideTheLastRecord,
    /// The file is cut between two records in the middle.
    CutBetweenRecords,
}

/// Damage the log of the database at `path` and return its new contents.
fn damage(path: &Path, damage: Damage) -> Vec<u8> {
    let file = wal_file(path);
    let mut log = std::fs::read(&file).unwrap();
    let starts = record_starts(&log);
    assert!(starts.len() > 100, "{} records", starts.len());
    let middle = starts[starts.len() / 2];
    match damage {
        Damage::FlippedByte => log[middle + 7 + 5] ^= 0xff,
        Damage::CutInsideARecord => log.truncate(middle + 7 + 5),
        Damage::CutInsideTheLastRecord => log.truncate(starts[starts.len() - 1] + 7 + 5),
        Damage::CutBetweenRecords => log.truncate(middle),
    }
    std::fs::write(&file, &log).unwrap();
    log
}

/// The keys `key0..` that exist, which must be a prefix of the writes with
/// the values written; returns how many.
async fn surviving_prefix(storage: &RocksDBStorage) -> usize {
    assert_eq!(storage.get_string("flushed").await.unwrap().as_deref(), Some("before"));
    let mut count = 0;
    let mut ended = false;
    for i in 0..KEYS {
        match storage.get_string(&format!("key{}", i)).await.unwrap() {
            Some(value) => {
                assert!(!ended, "key{} is there but an earlier key is missing", i);
                assert_eq!(value, value_of(i));
                count += 1;
            }
            None => ended = true,
        }
    }
    count
}

#[test]
fn the_recovery_mode_parses_and_defaults_to_point_in_time() {
    assert_eq!("point-in-time".parse::<WalRecoveryMode>().unwrap(), WalRecoveryMode::PointInTime);
    assert_eq!(" Strict ".parse::<WalRecoveryMode>().unwrap(), WalRecoveryMode::Strict);
    let error = "lenient".parse::<WalRecoveryMode>().unwrap_err().to_string();
    for expected in ["lenient", "point-in-time", "strict"] {
        assert!(error.contains(expected), "{:?} should mention {:?}", error, expected);
    }
    assert_eq!(WalRecoveryMode::default(), WalRecoveryMode::PointInTime);
    assert_eq!(Config::default().wal_recovery, WalRecoveryMode::PointInTime);
    assert_eq!(StorageOptions::default().wal_recovery, WalRecoveryMode::PointInTime);
    let config = Config { wal_recovery: WalRecoveryMode::Strict, ..Config::default() };
    assert_eq!(StorageOptions::from(&config).wal_recovery, WalRecoveryMode::Strict);
    assert_eq!(WalRecoveryMode::Strict.to_string(), "strict");
    assert_eq!(WalRecoveryMode::PointInTime.to_string(), "point-in-time");
}

/// A log that is complete opens in both modes, with nothing to report.
#[tokio::test]
async fn an_undamaged_log_opens_in_both_modes() {
    for format in FORMATS {
        for mode in [WalRecoveryMode::Strict, WalRecoveryMode::PointInTime] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("db");
            database_with_a_log(&path, format).await;
            record_starts(&std::fs::read(wal_file(&path)).unwrap());
            let outcome = check_database(&path).unwrap();
            assert!(outcome.is_clean(), "format {}: {:?}", format, outcome.problems);
            let storage = RocksDBStorage::with_options(&path, &options(format, mode)).unwrap();
            assert_eq!(storage.wal_findings(), &[], "format {} {}", format, mode);
            assert_eq!(surviving_prefix(&storage).await, KEYS, "format {} {}", format, mode);
        }
    }
}

/// Damage in the middle of the log: strict refuses and changes nothing;
/// the default recovers the writes before the damage and says what it
/// dropped.
#[tokio::test]
async fn a_log_damaged_in_the_middle_is_refused_by_strict_and_reported_by_the_default() {
    for format in FORMATS {
        for kind in [Damage::FlippedByte, Damage::CutInsideARecord] {
            let what = format!("format {} {:?}", format, kind);
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("db");
            database_with_a_log(&path, format).await;
            let file = wal_file(&path);
            let damaged = damage(&path, kind);

            for _ in 0..2 {
                let error = match RocksDBStorage::with_options(&path, &options(format, WalRecoveryMode::Strict)) {
                    Err(DiskDBError::Database(message)) => message,
                    Err(other) => panic!("{}: {:?}", what, other),
                    Ok(_) => panic!("{}: strict recovery opened a damaged log", what),
                };
                for expected in ["Corruption", "DISKDB_WAL_RECOVERY=strict", "Nothing was changed", "point-in-time"] {
                    assert!(error.contains(expected), "{}: {:?} should mention {:?}", what, error, expected);
                }
                assert_eq!(std::fs::read(&file).unwrap(), damaged, "{}: the refused open changed the log", what);
            }

            // `check` reads what a server would, and says so if the log is
            // damaged before its end. A cut looks like a crash.
            let outcome = check_database(&path).unwrap();
            let wal_problems: Vec<&String> =
                outcome.problems.iter().filter(|problem| problem.contains("write-ahead log")).collect();
            assert_eq!(wal_problems.len(), usize::from(kind == Damage::FlippedByte), "{}: {:?}", what, outcome.problems);
            assert_eq!(std::fs::read(&file).unwrap(), damaged, "{}: the check changed the log", what);

            let recovered = {
                let storage = RocksDBStorage::with_options(&path, &options(format, WalRecoveryMode::PointInTime)).unwrap();
                let findings = storage.wal_findings();
                assert_eq!(findings.len(), 1, "{}: {:?}", what, findings);
                assert_eq!(Path::new(&findings[0].file).file_name(), file.file_name(), "{}", what);
                assert!(findings[0].dropped_bytes > 0, "{}", what);
                assert_eq!(findings[0].is_incomplete_last_record(), kind == Damage::CutInsideARecord, "{}: {:?}", what, findings);
                let recovered = surviving_prefix(&storage).await;
                assert!(recovered > KEYS / 4 && recovered < KEYS * 3 / 4, "{}: {} keys", what, recovered);
                // The database is usable.
                storage.set("after", DataType::String("x".to_string())).await.unwrap();
                recovered
            };
            // The damaged log is gone after the recovery: nothing is
            // reported again, and strict opens.
            for mode in [WalRecoveryMode::PointInTime, WalRecoveryMode::Strict] {
                let storage = RocksDBStorage::with_options(&path, &options(format, mode)).unwrap();
                assert_eq!(storage.wal_findings(), &[], "{}", what);
                assert_eq!(surviving_prefix(&storage).await, recovered, "{}", what);
                assert_eq!(storage.get_string("after").await.unwrap().as_deref(), Some("x"));
            }
        }
    }
}

/// A last record cut off at the end of the file is what a crash leaves:
/// the default recovers without it and does not call it damage; strict
/// refuses. A log cut exactly between two records is a complete, shorter
/// log to both.
#[tokio::test]
async fn a_torn_last_record_is_recovered_by_the_default_and_refused_by_strict() {
    for format in FORMATS {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        database_with_a_log(&path, format).await;
        damage(&path, Damage::CutInsideTheLastRecord);
        assert!(RocksDBStorage::with_options(&path, &options(format, WalRecoveryMode::Strict)).is_err());
        let outcome = check_database(&path).unwrap();
        assert!(outcome.is_clean(), "format {}: {:?}", format, outcome.problems);
        let storage = RocksDBStorage::with_options(&path, &options(format, WalRecoveryMode::PointInTime)).unwrap();
        let findings = storage.wal_findings();
        assert_eq!(findings.len(), 1, "format {}: {:?}", format, findings);
        assert!(findings[0].is_incomplete_last_record(), "format {}: {:?}", format, findings);
        // Format 2 writes each command as one record; so does format 1.
        assert_eq!(surviving_prefix(&storage).await, KEYS - 1, "format {}", format);
        drop(storage);

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        database_with_a_log(&path, format).await;
        damage(&path, Damage::CutBetweenRecords);
        let storage = RocksDBStorage::with_options(&path, &options(format, WalRecoveryMode::Strict)).unwrap();
        assert_eq!(storage.wal_findings(), &[]);
        let recovered = surviving_prefix(&storage).await;
        assert!(recovered > KEYS / 4 && recovered < KEYS * 3 / 4, "format {}: {} keys", format, recovered);
    }
}

// ---------------------------------------------------------------------------
// The real binary
// ---------------------------------------------------------------------------

struct ServerProcess {
    child: Child,
    port: u16,
}

fn server_command(path: &Path, format: u32, mode: Option<&str>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
    command
        .env("DISKDB_PATH", path)
        .env("DISKDB_PORT", "0")
        .env("DISKDB_SYNC", "always")
        .env("DISKDB_STORAGE_FORMAT", format.to_string())
        .env_remove("DISKDB_BIND")
        .env_remove("DISKDB_TCP")
        .env_remove("DISKDB_UNIX_SOCKET")
        .env_remove("DISKDB_USE_TLS")
        .env_remove("DISKDB_PASSWORD")
        .env_remove("DISKDB_PASSWORD_FILE")
        .env_remove("DISKDB_WAL_RECOVERY")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(mode) = mode {
        command.env("DISKDB_WAL_RECOVERY", mode);
    }
    command
}

impl ServerProcess {
    fn start(path: &Path, format: u32, mode: Option<&str>) -> ServerProcess {
        let mut server = ServerProcess { child: server_command(path, format, mode).spawn().unwrap(), port: 0 };
        server.port = common::wait_for_tcp_port(&mut server.child, DEADLINE);
        server
    }

    fn command(&self, lines: &[String]) -> Vec<String> {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        let mut reader = BufReader::new(stream);
        let mut replies = Vec::new();
        for line in lines {
            reader.get_mut().write_all(format!("{}\n", line).as_bytes()).unwrap();
            let mut reply = String::new();
            assert!(reader.read_line(&mut reply).unwrap() > 0, "the server closed the connection after {:?}", line);
            replies.push(reply.trim_end().to_string());
        }
        replies
    }

    /// SIGKILL: no shutdown code runs. Returns what the server wrote to
    /// standard error.
    fn kill(mut self) -> String {
        self.child.kill().unwrap();
        self.finish()
    }

    /// SIGTERM: a clean shutdown, which must end with status 0.
    fn stop(mut self) -> String {
        let status = Command::new("kill").arg("-TERM").arg(self.child.id().to_string()).status().unwrap();
        assert!(status.success());
        let stderr = self.finish();
        stderr
    }

    fn finish(&mut self) -> String {
        self.child.wait().unwrap();
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            pipe.read_to_string(&mut stderr).unwrap();
        }
        stderr
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_to_exit(mut command: Command) -> Output {
    command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap().wait_with_output().unwrap()
}

fn sets(range: std::ops::Range<usize>) -> Vec<String> {
    range.map(|i| format!("SET key{} {}", i, value_of(i))).collect()
}

fn present(server: &ServerProcess) -> usize {
    let lines: Vec<String> = (0..KEYS).map(|i| format!("GET key{}", i)).collect();
    let replies = server.command(&lines);
    let count = replies.iter().take_while(|reply| reply.as_str() != "(nil)").count();
    for (i, reply) in replies.iter().enumerate() {
        assert_eq!(reply, &if i < count { value_of(i) } else { "(nil)".to_string() }, "key{}", i);
    }
    count
}

#[test]
fn an_invalid_recovery_mode_stops_startup() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let output = run_to_exit(server_command(&path, 2, Some("lenient")));
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    for expected in ["DISKDB_WAL_RECOVERY", "lenient", "point-in-time", "strict"] {
        assert!(stderr.contains(expected), "{:?} should mention {:?}", stderr, expected);
    }
    assert!(!path.exists(), "a refused start must not create the database");
    // An empty value is unset, as for the other settings.
    let server = ServerProcess::start(&path, 2, Some(""));
    assert_eq!(server.command(&["PING".to_string()]), ["PONG"]);
}

/// Through the real server: a kill and a clean stop both leave a log that
/// strict accepts; a damaged log makes strict exit with status 1 and a
/// message, and makes the default log an error and serve the prefix.
#[test]
fn the_server_refuses_or_reports_a_damaged_log() {
    for format in FORMATS {
        let what = format!("format {}", format);
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");

        // An ordinary kill under `always`: every record is complete.
        let server = ServerProcess::start(&path, format, Some("strict"));
        assert!(server.command(&sets(0..100)).iter().all(|reply| reply == "OK"));
        server.kill();
        let server = ServerProcess::start(&path, format, Some("strict"));
        assert_eq!(present(&server), 100, "{}", what);
        assert!(server.command(&sets(100..200)).iter().all(|reply| reply == "OK"));
        // A clean stop.
        let stderr = server.stop();
        assert!(!stderr.contains("WRITE-AHEAD LOG"), "{}: {}", what, stderr);
        let server = ServerProcess::start(&path, format, Some("strict"));
        assert_eq!(present(&server), 200, "{}", what);
        assert!(server.command(&sets(200..KEYS)).iter().all(|reply| reply == "OK"));
        let stderr = server.kill();
        assert!(!stderr.contains("WRITE-AHEAD LOG"), "{}: {}", what, stderr);

        // The log now holds the last hundred writes. Damage it.
        let file = wal_file(&path);
        let mut log = std::fs::read(&file).unwrap();
        let starts = record_starts(&log);
        assert!(starts.len() >= 100, "{}: {} records", what, starts.len());
        log[starts[starts.len() / 2] + 7 + 5] ^= 0xff;
        std::fs::write(&file, &log).unwrap();

        // `diskdb check` finds it and exits with status 3.
        let mut check = Command::new(env!("CARGO_BIN_EXE_diskdb"));
        check.arg("check").arg("--path").arg(&path).env_remove("RUST_LOG");
        let output = run_to_exit(check);
        assert_eq!(output.status.code(), Some(3), "{}: {:?}", what, output);
        assert!(String::from_utf8_lossy(&output.stdout).contains("write-ahead log is damaged"), "{}: {:?}", what, output);

        // Strict: status 1, a message, nothing listening, nothing changed.
        let output = run_to_exit(server_command(&path, format, Some("strict")));
        assert_eq!(output.status.code(), Some(1), "{}: {:?}", what, output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        for expected in ["cannot open database", "Corruption", "DISKDB_WAL_RECOVERY=strict", "Nothing was changed"] {
            assert!(stderr.contains(expected), "{}: {:?} should mention {:?}", what, stderr, expected);
        }
        assert!(output.stdout.is_empty(), "{}: {:?}", what, output);
        assert_eq!(std::fs::read(&file).unwrap(), log, "{}: the refused start changed the log", what);

        // The default: an error on standard error that names the file, and
        // the writes before the damage.
        let server = ServerProcess::start(&path, format, None);
        let recovered = present(&server);
        assert!((201..KEYS).contains(&recovered), "{}: {} keys", what, recovered);
        let stderr = server.stop();
        assert!(stderr.contains("WRITE-AHEAD LOG DAMAGED"), "{}: {}", what, stderr);
        assert!(stderr.contains(file.file_name().unwrap().to_str().unwrap()), "{}: {}", what, stderr);
        assert!(stderr.contains("checksum mismatch"), "{}: {}", what, stderr);

        // Once recovered, nothing is reported again and strict starts.
        let server = ServerProcess::start(&path, format, Some("strict"));
        assert_eq!(present(&server), recovered, "{}", what);
        let stderr = server.stop();
        assert!(!stderr.contains("WRITE-AHEAD LOG"), "{}: {}", what, stderr);
    }
}

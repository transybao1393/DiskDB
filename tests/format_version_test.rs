//! Tests for the on-disk storage format marker and the reserved key namespace.

use diskdb::commands::CommandExecutor;
use diskdb::data_types::DataType;
use diskdb::protocol::{Request, Response};
use diskdb::storage::format::{
    FormatMarker, CURRENT_FORMAT_VERSION, DEFAULT_NEW_FORMAT_VERSION, FORMAT_MARKER_KEY, FORMAT_MARKER_MAGIC,
};
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::Storage;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod common;

/// Upper bound for anything that should happen promptly. It is only reached
/// when something is broken, so it is generous for slow CI machines.
const DEADLINE: Duration = Duration::from_secs(60);

const RESERVED_ERROR: &str = "reserved for internal use";

fn string(value: &str) -> DataType {
    DataType::String(value.to_string())
}

fn marker(format_version: u32, min_reader_version: u32) -> FormatMarker {
    FormatMarker { format_version, min_reader_version }
}

/// Open the database directly, the way a tool with no knowledge of DiskDB would.
fn raw_open(path: &Path) -> rocksdb::DB {
    let mut opts = rocksdb::Options::default();
    opts.create_if_missing(true);
    rocksdb::DB::open(&opts, path).unwrap()
}

/// The marker bytes as stored, read without going through DiskDB.
fn raw_marker(path: &Path) -> Option<Vec<u8>> {
    raw_open(path).get(FORMAT_MARKER_KEY).unwrap()
}

/// Every entry in the database, read without going through DiskDB.
fn raw_dump(path: &Path) -> Vec<(Vec<u8>, Vec<u8>)> {
    raw_open(path)
        .iterator(rocksdb::IteratorMode::Start)
        .map(|entry| {
            let (key, value) = entry.unwrap();
            (key.to_vec(), value.to_vec())
        })
        .collect()
}

/// Build a database the way DiskDB did before the marker existed: user keys
/// holding bincode, nothing else. `marker_bytes` adds a hand-written marker.
fn build_database(path: &Path, keys: usize, marker_bytes: Option<&[u8]>) {
    let db = raw_open(path);
    for i in 0..keys {
        let value = bincode::serialize(&string(&format!("old{}", i))).unwrap();
        db.put(format!("key{}", i).as_bytes(), value).unwrap();
    }
    if let Some(bytes) = marker_bytes {
        db.put(FORMAT_MARKER_KEY, bytes).unwrap();
    }
    db.flush().unwrap();
}

/// Every way a new database comes to be: with nothing asked for, which is
/// format 2, and with each format asked for by name. The second item is the
/// marker the database must get.
const NEW_DATABASES: [(Option<u32>, (u32, u32)); 3] = [(None, (2, 2)), (Some(1), (1, 1)), (Some(2), (2, 2))];

/// The options a database of [`NEW_DATABASES`] is created with.
fn options_for(format: Option<u32>) -> StorageOptions {
    match format {
        Some(format) => StorageOptions { new_database_format: format, ..StorageOptions::default() },
        None => StorageOptions::default(),
    }
}

fn open_error(path: &Path) -> String {
    match RocksDBStorage::new(path) {
        Ok(_) => panic!("the database should have been refused"),
        Err(e) => e.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Open-time rules
// ---------------------------------------------------------------------------

#[test]
fn marker_key_and_layout_are_fixed() {
    // These bytes are on disk in every database; changing them is a format break.
    assert_eq!(FORMAT_MARKER_KEY, b"\x00diskdb\x00format");
    assert_eq!(FORMAT_MARKER_MAGIC, *b"DKDB");
    assert_eq!(CURRENT_FORMAT_VERSION, 1);
    assert_eq!(marker(1, 1).encode(), *b"DKDB\x01\x00\x00\x00\x01\x00\x00\x00");
    assert_eq!(marker(2, 2).encode(), *b"DKDB\x02\x00\x00\x00\x02\x00\x00\x00");
}

/// What a new database is when nothing is asked for. Unmarked data stays
/// format 1 whatever this is: see
/// `unmarked_database_with_data_is_stamped_and_stays_usable`.
#[test]
fn a_new_database_is_format_2_by_default() {
    assert_eq!(DEFAULT_NEW_FORMAT_VERSION, 2);
    assert_eq!(StorageOptions::default().new_database_format, 2);
    assert_eq!(diskdb::Config::default().storage_format, 2);
    assert_eq!(StorageOptions::from(&diskdb::Config::default()).new_database_format, 2);

    let dir = TempDir::new().unwrap();
    let storage = RocksDBStorage::new(dir.path()).unwrap();
    assert_eq!(storage.format(), marker(2, 2));
    assert!(storage.command_engine().is_some(), "a format-2 database runs commands on its own engine");
    drop(storage);
    assert_eq!(raw_marker(dir.path()), Some(marker(2, 2).encode().to_vec()));
}

#[tokio::test]
async fn new_database_is_stamped_and_reopening_changes_nothing() {
    for (format, (format_version, min_reader_version)) in NEW_DATABASES {
        let expected = marker(format_version, min_reader_version);
        let dir = TempDir::new().unwrap();
        {
            let storage = RocksDBStorage::with_options(dir.path(), &options_for(format)).unwrap();
            assert_eq!(storage.format(), expected, "{:?}", format);
        }
        let stamped = raw_dump(dir.path());
        assert_eq!(stamped, vec![(FORMAT_MARKER_KEY.to_vec(), expected.encode().to_vec())], "{:?}", format);

        // Reopened with nothing asked for, and with the other format asked
        // for: the database keeps the format it was created in.
        for reopen in [None, Some(1), Some(2)] {
            let storage = RocksDBStorage::with_options(dir.path(), &options_for(reopen)).unwrap();
            assert_eq!(storage.format(), expected, "{:?} reopened with {:?}", format, reopen);
            storage.set("k", string("v")).await.unwrap();
            assert!(storage.delete("k").await.unwrap());
        }
        assert_eq!(raw_dump(dir.path()), stamped, "{:?}", format);
    }
}

#[tokio::test]
async fn unmarked_database_with_data_is_stamped_and_stays_usable() {
    let dir = TempDir::new().unwrap();
    build_database(dir.path(), 200, None);
    assert_eq!(raw_marker(dir.path()), None);

    {
        let storage = RocksDBStorage::new(dir.path()).unwrap();
        assert_eq!(storage.format(), marker(1, 1));
        for i in 0..200 {
            assert_eq!(
                storage.get(&format!("key{}", i)).await.unwrap(),
                Some(string(&format!("old{}", i))),
                "key{}",
                i
            );
        }
        storage.set("key0", string("rewritten")).await.unwrap();
        storage.set("new", string("value")).await.unwrap();
        assert!(storage.delete("key1").await.unwrap());
    }

    assert_eq!(raw_marker(dir.path()), Some(marker(1, 1).encode().to_vec()));
    // 200 old keys, minus one deleted, plus one new, plus the marker.
    assert_eq!(raw_dump(dir.path()).len(), 201);

    let storage = RocksDBStorage::new(dir.path()).unwrap();
    assert_eq!(storage.format(), marker(1, 1));
    assert_eq!(storage.get("key0").await.unwrap(), Some(string("rewritten")));
    assert_eq!(storage.get("key1").await.unwrap(), None);
    assert_eq!(storage.get("key199").await.unwrap(), Some(string("old199")));
    assert_eq!(storage.get("new").await.unwrap(), Some(string("value")));
}

#[test]
fn database_needing_a_newer_reader_is_refused_and_left_alone() {
    let dir = TempDir::new().unwrap();
    let newer = marker(4, 3).encode();
    build_database(dir.path(), 50, Some(&newer));
    let before = raw_dump(dir.path());
    assert_eq!(before.len(), 51);

    let err = open_error(dir.path());
    assert!(err.contains("format version 4"), "should name the database's format version: {}", err);
    assert!(err.contains("at least format version 3"), "should name the minimum reader version: {}", err);
    assert!(err.contains("supports format version 2"), "should name this binary's version: {}", err);

    // A second attempt is refused the same way, and nothing was changed.
    assert_eq!(open_error(dir.path()), err);
    assert_eq!(raw_marker(dir.path()), Some(newer.to_vec()));
    assert_eq!(raw_dump(dir.path()), before);
}

#[tokio::test]
async fn newer_format_with_a_compatible_reader_version_opens_and_keeps_its_marker() {
    let dir = TempDir::new().unwrap();
    let additive = marker(2, 1).encode();
    build_database(dir.path(), 50, Some(&additive));

    for _ in 0..2 {
        let storage = RocksDBStorage::new(dir.path()).unwrap();
        assert_eq!(storage.format(), marker(2, 1));
        assert_eq!(storage.get("key7").await.unwrap(), Some(string("old7")));
        storage.set("written_by_v1", string("yes")).await.unwrap();
        assert_eq!(storage.get("written_by_v1").await.unwrap(), Some(string("yes")));
        storage.flush().await.unwrap();
    }

    // Not rewritten downward to (1, 1).
    assert_eq!(raw_marker(dir.path()), Some(additive.to_vec()));
}

#[test]
fn corrupt_marker_is_refused() {
    let good = marker(1, 1).encode();
    let mut bad_magic = good;
    bad_magic[0] = b'X';
    let mut too_long = good.to_vec();
    too_long.push(0);

    let cases: [(&str, &[u8]); 5] = [
        ("bad magic", &bad_magic),
        ("too short", &good[..11]),
        ("too long", &too_long),
        ("empty", &[]),
        ("bincode instead of a marker", &bincode::serialize(&string("DKDB")).unwrap()),
    ];
    for (what, bytes) in cases {
        let dir = TempDir::new().unwrap();
        build_database(dir.path(), 10, Some(bytes));
        let before = raw_dump(dir.path());

        let err = open_error(dir.path());
        assert!(err.contains("Corrupt storage format marker"), "{}: {}", what, err);
        assert_eq!(raw_dump(dir.path()), before, "{}: the database was modified", what);
    }
}

#[tokio::test]
async fn backup_carries_the_marker() {
    for (format, (format_version, min_reader_version)) in NEW_DATABASES {
        let expected = marker(format_version, min_reader_version);
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("db");
        let options = StorageOptions { backup_dir: Some(dir.path().join("backups")), ..options_for(format) };

        let storage = RocksDBStorage::with_options(&db_path, &options).unwrap();
        storage.set("k", string("v")).await.unwrap();
        let backup_path = storage.backup(Some("snap")).await.unwrap();

        assert_eq!(raw_marker(Path::new(&backup_path)), Some(expected.encode().to_vec()), "{:?}", format);

        // Opened with nothing asked for, the backup is in the format of
        // the database it was taken from.
        let backup = RocksDBStorage::new(&backup_path).unwrap();
        assert_eq!(backup.format(), expected, "{:?}", format);
        assert_eq!(backup.get("k").await.unwrap(), Some(string("v")), "{:?}", format);
    }
}

#[tokio::test]
async fn backup_of_a_newer_additive_format_keeps_that_marker() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("db");
    build_database(&db_path, 5, Some(&marker(2, 1).encode()));
    let options = StorageOptions { backup_dir: Some(dir.path().join("backups")), ..StorageOptions::default() };

    let storage = RocksDBStorage::with_options(&db_path, &options).unwrap();
    let backup_path = storage.backup(Some("snap")).await.unwrap();
    assert_eq!(raw_marker(Path::new(&backup_path)), Some(marker(2, 1).encode().to_vec()));
}

// ---------------------------------------------------------------------------
// Reserved key namespace
// ---------------------------------------------------------------------------

fn executor(format: Option<u32>) -> (TempDir, Arc<RocksDBStorage>, CommandExecutor) {
    let dir = TempDir::new().unwrap();
    let storage = Arc::new(RocksDBStorage::with_options(dir.path(), &options_for(format)).unwrap());
    let executor = CommandExecutor::new(storage.clone());
    (dir, storage, executor)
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

fn is_reserved_error<T: std::fmt::Debug>(result: &diskdb::Result<T>) -> bool {
    matches!(result, Err(diskdb::DiskDBError::Command(msg)) if msg.contains(RESERVED_ERROR))
}

/// The guard itself, below any parser: every key-taking `Storage` method,
/// in a database of either format.
#[tokio::test]
async fn storage_rejects_reserved_keys_in_every_method() {
    for (format, _) in NEW_DATABASES {
        let dir = TempDir::new().unwrap();
        let storage = RocksDBStorage::with_options(dir.path(), &options_for(format)).unwrap();
        let storage: &dyn Storage = &storage;
        let marker_key = std::str::from_utf8(FORMAT_MARKER_KEY).unwrap();

        for key in [marker_key, "\0", "\0other"] {
            assert!(is_reserved_error(&storage.get(key).await), "{:?}: get {:?}", format, key);
            assert!(is_reserved_error(&storage.set(key, string("x")).await), "{:?}: set {:?}", format, key);
            assert!(is_reserved_error(&storage.delete(key).await), "{:?}: delete {:?}", format, key);
            assert!(is_reserved_error(&storage.exists(key).await), "{:?}: exists {:?}", format, key);
            assert!(is_reserved_error(&storage.get_type(key).await), "{:?}: get_type {:?}", format, key);
            assert!(is_reserved_error(&storage.get_string(key).await), "{:?}: get_string {:?}", format, key);
            assert!(
                is_reserved_error(&storage.get_or_create_list(key).await),
                "{:?}: get_or_create_list {:?}",
                format,
                key
            );
            assert!(is_reserved_error(&storage.get_or_create_set(key).await), "{:?}: get_or_create_set {:?}", format, key);
            assert!(
                is_reserved_error(&storage.get_or_create_hash(key).await),
                "{:?}: get_or_create_hash {:?}",
                format,
                key
            );
            assert!(
                is_reserved_error(&storage.get_or_create_sorted_set(key).await),
                "{:?}: get_or_create_sorted_set {:?}",
                format,
                key
            );
            assert!(
                is_reserved_error(&storage.get_or_create_stream(key).await),
                "{:?}: get_or_create_stream {:?}",
                format,
                key
            );
        }

        // A NUL anywhere but the first byte is an ordinary key.
        storage.set("a\0b", string("fine")).await.unwrap();
        assert_eq!(storage.get("a\0b").await.unwrap(), Some(string("fine")), "{:?}", format);
        assert!(storage.delete("a\0b").await.unwrap(), "{:?}", format);
    }
}

#[tokio::test]
async fn storage_multi_key_calls_with_a_reserved_key_do_nothing() {
    for (format, (format_version, min_reader_version)) in NEW_DATABASES {
        let expected = marker(format_version, min_reader_version);
        let dir = TempDir::new().unwrap();
        {
            let storage = RocksDBStorage::with_options(dir.path(), &options_for(format)).unwrap();
            storage.set("a", string("1")).await.unwrap();
            storage.set("b", string("2")).await.unwrap();

            let marker_key = String::from_utf8(FORMAT_MARKER_KEY.to_vec()).unwrap();
            // The reserved key in every position, including last.
            for keys in [
                vec![marker_key.clone(), "a".to_string(), "b".to_string()],
                vec!["a".to_string(), marker_key.clone(), "b".to_string()],
                vec!["a".to_string(), "b".to_string(), marker_key.clone()],
            ] {
                assert!(is_reserved_error(&storage.delete_multiple(&keys).await), "{:?}: {:?}", format, keys);
                assert!(is_reserved_error(&storage.exists_multiple(&keys).await), "{:?}: {:?}", format, keys);
            }

            assert_eq!(storage.exists_multiple(&["a".to_string(), "b".to_string()]).await.unwrap(), 2, "{:?}", format);
            assert_eq!(storage.format(), expected, "{:?}", format);
        }
        assert_eq!(raw_marker(dir.path()), Some(expected.encode().to_vec()), "{:?}", format);
    }
}

/// Every command family, through whichever parser this build uses, in a
/// database of either format. The Rust parser and the C parser both pass a
/// NUL byte through as part of the key, so each command must reach the
/// storage guard and come back as an error.
#[tokio::test]
async fn commands_reject_reserved_keys() {
    for (format, (format_version, min_reader_version)) in NEW_DATABASES {
        let expected = marker(format_version, min_reader_version);
        let (dir, storage, executor) = executor(format);
        let marker_key = std::str::from_utf8(FORMAT_MARKER_KEY).unwrap();

        for key in [marker_key, "\0mine"] {
            let commands = [
                format!("GET {}", key),
                format!("SET {} value", key),
                format!("DEL {}", key),
                format!("EXISTS {}", key),
                format!("TYPE {}", key),
                format!("INCR {}", key),
                format!("DECR {}", key),
                format!("INCRBY {} 5", key),
                format!("APPEND {} tail", key),
                format!("LPUSH {} a", key),
                format!("RPUSH {} a", key),
                format!("LPOP {}", key),
                format!("LRANGE {} 0 -1", key),
                format!("LLEN {}", key),
                format!("HSET {} field value", key),
                format!("HGET {} field", key),
                format!("HGETALL {}", key),
                format!("SADD {} member", key),
                format!("SMEMBERS {}", key),
                format!("ZADD {} 1 member", key),
                format!("ZRANGE {} 0 -1", key),
            ];
            for cmd in &commands {
                let response = run(&executor, cmd).await;
                assert!(
                    matches!(&response, Response::Error(msg) if msg.contains(RESERVED_ERROR)),
                    "{:?}: {:?} should be rejected as a reserved key, got {:?}",
                    format,
                    cmd,
                    response
                );
            }
        }

        // The executor is still usable after the rejections.
        assert_eq!(run(&executor, "SET normal value").await, Response::Ok, "{:?}", format);
        assert_eq!(run(&executor, "GET normal").await, Response::String(Some("value".to_string())), "{:?}", format);

        // Nothing reserved was created, and the marker is intact.
        drop(executor);
        assert_eq!(storage.format(), expected, "{:?}", format);
        drop(storage);
        let reserved: Vec<_> = raw_dump(dir.path()).into_iter().filter(|(key, _)| key.first() == Some(&0)).collect();
        assert_eq!(reserved, vec![(FORMAT_MARKER_KEY.to_vec(), expected.encode().to_vec())], "{:?}", format);
    }
}

#[tokio::test]
async fn multi_key_del_and_exists_with_a_reserved_key_touch_nothing() {
    for (format, (format_version, min_reader_version)) in NEW_DATABASES {
        let (dir, storage, executor) = executor(format);
        let marker_key = std::str::from_utf8(FORMAT_MARKER_KEY).unwrap();
        assert_eq!(run(&executor, "SET a 1").await, Response::Ok, "{:?}", format);
        assert_eq!(run(&executor, "SET b 2").await, Response::Ok, "{:?}", format);

        for cmd in [
            format!("EXISTS a {} b", marker_key),
            format!("EXISTS a b {}", marker_key),
            format!("DEL a {} b", marker_key),
            format!("DEL a b {}", marker_key),
            format!("DEL {} a b", marker_key),
        ] {
            let response = run(&executor, &cmd).await;
            assert!(
                matches!(&response, Response::Error(msg) if msg.contains(RESERVED_ERROR)),
                "{:?}: {:?} should be rejected, got {:?}",
                format,
                cmd,
                response
            );
        }

        assert_eq!(run(&executor, "EXISTS a b").await, Response::Integer(2), "{:?}", format);
        assert_eq!(run(&executor, "GET a").await, Response::String(Some("1".to_string())), "{:?}", format);
        assert_eq!(run(&executor, "GET b").await, Response::String(Some("2".to_string())), "{:?}", format);
        assert_eq!(run(&executor, "DEL a b").await, Response::Integer(2), "{:?}", format);

        drop(executor);
        drop(storage);
        assert_eq!(
            raw_marker(dir.path()),
            Some(marker(format_version, min_reader_version).encode().to_vec()),
            "{:?}",
            format
        );
    }
}

// ---------------------------------------------------------------------------
// The real binary
// ---------------------------------------------------------------------------

/// The server on a port assigned by the operating system; it prints the port
/// to stdout once it listens.
fn server_command(db_path: &Path) -> Command {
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
        .env_remove("DISKDB_BACKUP_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

/// Kills the process when dropped, so a failing assertion leaves nothing behind.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn binary_exits_with_an_error_for_a_database_that_needs_a_newer_reader() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("db");
    let newer = marker(3, 3).encode();
    build_database(&db_path, 5, Some(&newer));
    let before = raw_dump(&db_path);

    let mut child = KillOnDrop(server_command(&db_path).stderr(Stdio::piped()).spawn().unwrap());

    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(start.elapsed() < DEADLINE, "the server kept running on a database it cannot read");
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stderr = String::new();
    child.0.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();

    assert!(!status.success(), "exit status should be non-zero, got {}", status);
    assert!(stderr.contains("Unsupported storage format"), "stderr: {}", stderr);
    assert!(stderr.contains("format version 3"), "stderr: {}", stderr);
    assert!(stderr.contains("supports format version 2"), "stderr: {}", stderr);

    assert_eq!(raw_dump(&db_path), before);
}

#[test]
fn server_rejects_reserved_keys_and_keeps_the_connection_open() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("db");
    build_database(&db_path, 5, None);

    let mut child = KillOnDrop(
        server_command(&db_path).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap(),
    );
    let port = common::wait_for_tcp_port(&mut child.0, DEADLINE);
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    let mut reader = BufReader::new(stream);
    let mut command = |cmd: &[u8]| -> String {
        reader.get_mut().write_all(cmd).unwrap();
        reader.get_mut().write_all(b"\n").unwrap();
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "server closed the connection after {:?}", String::from_utf8_lossy(cmd));
        line.trim_end().to_string()
    };

    // The unmarked database was stamped on startup and its data is served.
    assert_eq!(command(b"GET key3"), "old3");

    for cmd in [&b"GET \x00diskdb\x00format"[..], b"SET \x00diskdb\x00format x", b"DEL key3 \x00diskdb\x00format"] {
        let reply = command(cmd);
        assert!(reply.contains(RESERVED_ERROR), "{:?} -> {:?}", String::from_utf8_lossy(cmd), reply);
    }

    // Same connection, still working, and nothing was deleted.
    assert_eq!(command(b"GET key3"), "old3");
    assert_eq!(command(b"SET after ok"), "OK");

    drop(child);
    assert_eq!(raw_marker(&db_path), Some(marker(1, 1).encode().to_vec()));
}

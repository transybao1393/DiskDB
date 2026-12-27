//! Tests for embedded use through `diskdb::Database`.
//!
//! Commands given as text use single-token values, so the tests behave the
//! same with the Rust parser and with the `c_parser` feature.

use diskdb::config::SyncMode;
use diskdb::protocol::{Request, Response};
use diskdb::storage::format::FormatMarker;
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::{Config, Database, DiskDBError};
use std::collections::HashMap;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Generous: only reached when something is broken.
const IO_TIMEOUT: Duration = Duration::from_secs(60);

fn open() -> (TempDir, Database) {
    let dir = TempDir::new().unwrap();
    let db = Database::open(dir.path().join("db")).unwrap();
    (dir, db)
}

fn string(value: &str) -> Response {
    Response::String(Some(value.to_string()))
}

fn strings(values: &[&str]) -> Response {
    Response::Array(values.iter().map(|value| string(value)).collect())
}

fn key(name: &str) -> String {
    name.to_string()
}

fn assert_command_error(result: diskdb::Result<impl std::fmt::Debug>, expected: &str) {
    match result {
        Err(DiskDBError::Command(message)) => {
            assert!(message.contains(expected), "expected {:?} in {:?}", expected, message)
        }
        other => panic!("expected a command error containing {:?}, got {:?}", expected, other),
    }
}

fn assert_send_sync_clone<T: Send + Sync + Clone + 'static>() {}

#[test]
fn handle_is_send_sync_and_clone() {
    assert_send_sync_clone::<Database>();
}

// ---------------------------------------------------------------------------
// The two generic methods
// ---------------------------------------------------------------------------

#[tokio::test]
async fn execute_str_runs_commands_of_every_type() {
    let (_dir, db) = open();

    // Strings and counters
    assert_eq!(db.execute_str("SET name diskdb").await.unwrap(), Response::Ok);
    assert_eq!(db.execute_str("GET name").await.unwrap(), string("diskdb"));
    assert_eq!(db.execute_str("APPEND name !").await.unwrap(), Response::Integer(7));
    assert_eq!(db.execute_str("INCR hits").await.unwrap(), Response::Integer(1));
    assert_eq!(db.execute_str("INCRBY hits 9").await.unwrap(), Response::Integer(10));
    assert_eq!(db.execute_str("DECR hits").await.unwrap(), Response::Integer(9));

    // List
    assert_eq!(db.execute_str("RPUSH list a b c").await.unwrap(), Response::Integer(3));
    assert_eq!(db.execute_str("LRANGE list 0 -1").await.unwrap(), strings(&["a", "b", "c"]));
    assert_eq!(db.execute_str("LPOP list").await.unwrap(), string("a"));
    assert_eq!(db.execute_str("LLEN list").await.unwrap(), Response::Integer(2));

    // Set
    assert_eq!(db.execute_str("SADD set x y").await.unwrap(), Response::Integer(2));
    assert_eq!(db.execute_str("SISMEMBER set x").await.unwrap(), Response::Integer(1));
    assert_eq!(db.execute_str("SCARD set").await.unwrap(), Response::Integer(2));

    // Hash
    assert_eq!(db.execute_str("HSET hash field value").await.unwrap(), Response::Integer(1));
    assert_eq!(db.execute_str("HGET hash field").await.unwrap(), string("value"));
    assert_eq!(db.execute_str("HGETALL hash").await.unwrap(), strings(&["field", "value"]));

    // Sorted set
    assert_eq!(db.execute_str("ZADD zset 2 two 1 one").await.unwrap(), Response::Integer(2));
    assert_eq!(db.execute_str("ZRANGE zset 0 -1").await.unwrap(), strings(&["one", "two"]));
    assert_eq!(db.execute_str("ZSCORE zset two").await.unwrap(), string("2"));

    // JSON
    assert_eq!(db.execute_str("JSON.SET doc $ 42").await.unwrap(), Response::Ok);
    assert_eq!(db.execute_str("JSON.GET doc $").await.unwrap(), string("42"));

    // Stream
    assert_eq!(db.execute_str("XADD stream 1-1 kind login").await.unwrap(), string("1-1"));
    assert_eq!(db.execute_str("XLEN stream").await.unwrap(), Response::Integer(1));

    // Utility
    assert_eq!(db.execute_str("PING").await.unwrap(), string("PONG"));
    assert_eq!(db.execute_str("TYPE zset").await.unwrap(), string("zset"));
    assert_eq!(db.execute_str("EXISTS name list nothing").await.unwrap(), Response::Integer(2));
    assert_eq!(db.execute_str("DEL name list nothing").await.unwrap(), Response::Integer(2));
    assert_eq!(db.execute_str("GET name").await.unwrap(), Response::Null);
}

#[tokio::test]
async fn execute_runs_requests_of_every_type() {
    let (_dir, db) = open();

    // Values no command line could carry unchanged.
    let value = "  two  spaces,\ta tab and \"quotes\"  ";
    assert_eq!(
        db.execute(Request::Set { key: key("text"), value: value.to_string() }).await.unwrap(),
        Response::Ok
    );
    assert_eq!(db.execute(Request::Get { key: key("text") }).await.unwrap(), string(value));
    assert_eq!(db.execute(Request::Incr { key: key("n") }).await.unwrap(), Response::Integer(1));
    assert_eq!(db.execute(Request::DecrBy { key: key("n"), delta: 5 }).await.unwrap(), Response::Integer(-4));

    let values = vec!["a b".to_string(), "c".to_string()];
    assert_eq!(db.execute(Request::RPush { key: key("list"), values }).await.unwrap(), Response::Integer(2));
    assert_eq!(db.execute(Request::RPop { key: key("list"), count: None }).await.unwrap(), string("c"));
    assert_eq!(
        db.execute(Request::LRange { key: key("list"), start: 0, stop: -1 }).await.unwrap(),
        strings(&["a b"])
    );

    let members = vec!["m".to_string()];
    assert_eq!(db.execute(Request::SAdd { key: key("set"), members }).await.unwrap(), Response::Integer(1));
    assert_eq!(db.execute(Request::SMembers { key: key("set") }).await.unwrap(), strings(&["m"]));

    let hset = Request::HSet { key: key("hash"), field: key("f"), value: "v w".to_string() };
    assert_eq!(db.execute(hset).await.unwrap(), Response::Integer(1));
    assert_eq!(db.execute(Request::HGet { key: key("hash"), field: key("f") }).await.unwrap(), string("v w"));
    assert_eq!(
        db.execute(Request::HExists { key: key("hash"), field: key("other") }).await.unwrap(),
        Response::Integer(0)
    );

    let members = vec![(1.5, "a".to_string()), (0.5, "b".to_string())];
    assert_eq!(db.execute(Request::ZAdd { key: key("zset"), members }).await.unwrap(), Response::Integer(2));
    assert_eq!(
        db.execute(Request::ZRange { key: key("zset"), start: 0, stop: -1, with_scores: true }).await.unwrap(),
        strings(&["b", "0.5", "a", "1.5"])
    );
    assert_eq!(db.execute(Request::ZCard { key: key("zset") }).await.unwrap(), Response::Integer(2));

    let set = Request::JsonSet { key: key("doc"), path: key("$"), value: r#"{"a": [1, 2]}"#.to_string() };
    assert_eq!(db.execute(set).await.unwrap(), Response::Ok);
    assert_eq!(
        db.execute(Request::JsonGet { key: key("doc"), path: key("$") }).await.unwrap(),
        string(r#"{"a":[1,2]}"#)
    );
    assert_eq!(
        db.execute(Request::JsonDel { key: key("doc"), path: key("$") }).await.unwrap(),
        Response::Integer(1)
    );

    let fields = vec![("k".to_string(), "v".to_string())];
    assert_eq!(
        db.execute(Request::XAdd { key: key("stream"), id: key("5-0"), fields }).await.unwrap(),
        string("5-0")
    );
    assert_eq!(
        db.execute(Request::XRange { key: key("stream"), start: key("-"), end: key("+"), count: None })
            .await
            .unwrap(),
        strings(&["5-0", "k", "v"])
    );

    assert_eq!(db.execute(Request::Type { key: key("stream") }).await.unwrap(), string("stream"));
    assert_eq!(db.execute(Request::Echo { message: key("hi there") }).await.unwrap(), string("hi there"));
    assert_eq!(db.execute(Request::Exists { keys: vec![key("text"), key("doc")] }).await.unwrap(), Response::Integer(1));
    assert_eq!(db.execute(Request::Del { keys: vec![key("text"), key("n")] }).await.unwrap(), Response::Integer(2));
}

// ---------------------------------------------------------------------------
// Typed methods
// ---------------------------------------------------------------------------

#[tokio::test]
async fn typed_methods_return_rust_values() {
    let (_dir, db) = open();

    // Strings and counters
    db.set("s", "a value with spaces").await.unwrap();
    assert_eq!(db.get("s").await.unwrap().as_deref(), Some("a value with spaces"));
    assert_eq!(db.append("s", "!").await.unwrap(), 20);
    assert_eq!(db.incr("n").await.unwrap(), 1);
    assert_eq!(db.incr_by("n", 10).await.unwrap(), 11);
    assert_eq!(db.incr_by("n", -20).await.unwrap(), -9);
    assert_eq!(db.get("n").await.unwrap().as_deref(), Some("-9"));

    // Keys
    assert!(db.exists("s").await.unwrap());
    assert_eq!(db.key_type("s").await.unwrap().as_deref(), Some("string"));
    assert!(db.del("s").await.unwrap());
    assert!(!db.del("s").await.unwrap());
    assert!(!db.exists("s").await.unwrap());

    // Lists
    assert_eq!(db.rpush("l", &["b", "c"]).await.unwrap(), 2);
    assert_eq!(db.lpush("l", &["a"]).await.unwrap(), 3);
    assert_eq!(db.lrange("l", 0, -1).await.unwrap(), ["a", "b", "c"]);
    assert_eq!(db.lrange("l", 1, 1).await.unwrap(), ["b"]);
    assert_eq!(db.lpop("l").await.unwrap().as_deref(), Some("a"));
    assert_eq!(db.rpop("l").await.unwrap().as_deref(), Some("c"));
    assert_eq!(db.key_type("l").await.unwrap().as_deref(), Some("list"));

    // Sets
    assert_eq!(db.sadd("set", &["x", "y", "x"]).await.unwrap(), 2);
    assert_eq!(db.sadd("set", &["y", "z"]).await.unwrap(), 1);
    let mut members = db.smembers("set").await.unwrap();
    members.sort();
    assert_eq!(members, ["x", "y", "z"]);
    assert!(db.sismember("set", "x").await.unwrap());
    assert!(!db.sismember("set", "q").await.unwrap());

    // Hashes
    assert!(db.hset("h", "name", "Ada").await.unwrap());
    assert!(!db.hset("h", "name", "Ada Lovelace").await.unwrap());
    assert!(db.hset("h", "born", "1815").await.unwrap());
    assert_eq!(db.hget("h", "name").await.unwrap().as_deref(), Some("Ada Lovelace"));
    let expected: HashMap<String, String> =
        [("name", "Ada Lovelace"), ("born", "1815")].iter().map(|(f, v)| (f.to_string(), v.to_string())).collect();
    assert_eq!(db.hgetall("h").await.unwrap(), expected);

    // Sorted sets
    assert!(db.zadd("z", 3.0, "c").await.unwrap());
    assert!(db.zadd("z", 1.5, "a").await.unwrap());
    assert!(!db.zadd("z", 2.25, "c").await.unwrap());
    assert_eq!(db.zscore("z", "c").await.unwrap(), Some(2.25));
    assert_eq!(db.zrange("z", 0, -1).await.unwrap(), ["a", "c"]);
}

#[tokio::test]
async fn missing_keys_are_not_errors() {
    let (_dir, db) = open();

    assert_eq!(db.get("nope").await.unwrap(), None);
    assert!(!db.exists("nope").await.unwrap());
    assert!(!db.del("nope").await.unwrap());
    assert_eq!(db.key_type("nope").await.unwrap(), None);
    assert_eq!(db.lpop("nope").await.unwrap(), None);
    assert_eq!(db.rpop("nope").await.unwrap(), None);
    assert!(db.lrange("nope", 0, -1).await.unwrap().is_empty());
    assert!(db.smembers("nope").await.unwrap().is_empty());
    assert!(!db.sismember("nope", "m").await.unwrap());
    assert_eq!(db.hget("nope", "f").await.unwrap(), None);
    assert!(db.hgetall("nope").await.unwrap().is_empty());
    assert_eq!(db.zscore("nope", "m").await.unwrap(), None);
    assert!(db.zrange("nope", 0, -1).await.unwrap().is_empty());

    // A missing field or member of an existing key.
    db.hset("h", "f", "v").await.unwrap();
    db.zadd("z", 1.0, "m").await.unwrap();
    assert_eq!(db.hget("h", "other").await.unwrap(), None);
    assert_eq!(db.zscore("z", "other").await.unwrap(), None);

    assert_eq!(db.execute_str("GET nope").await.unwrap(), Response::Null);
    assert_eq!(db.execute(Request::LLen { key: key("nope") }).await.unwrap(), Response::Integer(0));
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wrong_type_is_an_err_from_every_entry_point() {
    let (_dir, db) = open();
    db.rpush("list", &["a"]).await.unwrap();
    db.set("text", "abc").await.unwrap();

    // Commands that the executor answers with an error reply...
    assert_command_error(db.get("list").await, "WRONGTYPE");
    assert_command_error(db.execute_str("GET list").await, "WRONGTYPE");
    assert_command_error(db.execute(Request::Get { key: key("list") }).await, "WRONGTYPE");
    assert_command_error(db.hget("list", "f").await, "WRONGTYPE");
    assert_command_error(db.smembers("text").await, "WRONGTYPE");
    assert_command_error(db.zscore("text", "m").await, "WRONGTYPE");
    assert_command_error(db.lrange("text", 0, -1).await, "WRONGTYPE");
    // ...and commands that it fails with an error value look the same.
    assert_command_error(db.incr("list").await, "WRONGTYPE");
    assert_command_error(db.rpush("text", &["a"]).await, "WRONGTYPE");
    assert_command_error(db.execute_str("SADD text m").await, "WRONGTYPE");
    assert_command_error(db.hset("list", "f", "v").await, "WRONGTYPE");
    assert_command_error(db.zadd("list", 1.0, "m").await, "WRONGTYPE");

    assert_command_error(db.incr("text").await, "not an integer");

    // Nothing was changed by the failed commands.
    assert_eq!(db.lrange("list", 0, -1).await.unwrap(), ["a"]);
    assert_eq!(db.get("text").await.unwrap().as_deref(), Some("abc"));
}

#[tokio::test]
async fn an_ok_result_never_holds_an_error_reply() {
    let (_dir, db) = open();

    // FLUSHDB is answered with an error reply by the executor.
    assert_command_error(db.execute(Request::FlushDb).await, "FLUSHDB");
    assert_command_error(db.execute_str("FLUSHDB").await, "FLUSHDB");

    db.set("max", &i64::MAX.to_string()).await.unwrap();
    assert_command_error(db.incr("max").await, "overflow");
    assert_command_error(db.execute(Request::DecrBy { key: key("max"), delta: i64::MIN }).await, "overflow");
}

#[tokio::test]
async fn text_that_does_not_parse_is_an_err() {
    let (_dir, db) = open();

    for command in ["", "NOSUCHCOMMAND a b", "GET", "INCRBY n notanumber"] {
        match db.execute_str(command).await {
            Err(DiskDBError::Protocol(_)) | Err(DiskDBError::InvalidCommand(_)) => {}
            other => panic!("{:?}: expected a parse error, got {:?}", command, other),
        }
    }
    // Nothing was created along the way.
    assert!(!db.exists("n").await.unwrap());
}

#[tokio::test]
async fn reserved_keys_are_rejected() {
    let (_dir, db) = open();
    let reserved = "\0diskdb\0format";

    assert_command_error(db.get(reserved).await, "reserved");
    assert_command_error(db.set(reserved, "x").await, "reserved");
    assert_command_error(db.incr("\0counter").await, "reserved");
    assert_command_error(db.exists(reserved).await, "reserved");
    assert_command_error(db.del(reserved).await, "reserved");
    assert_command_error(db.key_type(reserved).await, "reserved");
    assert_command_error(db.rpush("\0list", &["a"]).await, "reserved");
    assert_command_error(db.hset("\0hash", "f", "v").await, "reserved");
    assert_command_error(db.sadd("\0set", &["m"]).await, "reserved");
    assert_command_error(db.zadd("\0zset", 1.0, "m").await, "reserved");
    assert_command_error(db.execute(Request::Get { key: key(reserved) }).await, "reserved");
    // One reserved key makes the whole multi-key command fail.
    db.set("plain", "v").await.unwrap();
    assert_command_error(db.execute(Request::Del { keys: vec![key("plain"), key(reserved)] }).await, "reserved");
    assert!(db.exists("plain").await.unwrap());

    // The marker is intact: the database reopens.
    let format = db.format();
    drop(db);
    let db = Database::open(_dir.path().join("db")).unwrap();
    assert_eq!(db.format(), format);
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

#[tokio::test]
async fn data_survives_drop_and_reopen_in_every_sync_mode() {
    for sync_mode in [SyncMode::EverySec, SyncMode::Always, SyncMode::No] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let options = StorageOptions { sync_mode, ..StorageOptions::default() };

        let db = Database::open_with_options(&path, &options).unwrap();
        db.set("text", "kept").await.unwrap();
        db.incr_by("n", 7).await.unwrap();
        db.rpush("list", &["a", "b"]).await.unwrap();
        db.hset("hash", "f", "v").await.unwrap();
        let other = db.clone();
        drop(db);
        // Still open through the clone.
        assert!(Database::open_with_options(&path, &options).is_err());
        drop(other);

        let db = Database::open_with_options(&path, &options).unwrap();
        assert_eq!(db.get("text").await.unwrap().as_deref(), Some("kept"), "{}", sync_mode);
        assert_eq!(db.incr("n").await.unwrap(), 8, "{}", sync_mode);
        assert_eq!(db.lrange("list", 0, -1).await.unwrap(), ["a", "b"], "{}", sync_mode);
        assert_eq!(db.hget("hash", "f").await.unwrap().as_deref(), Some("v"), "{}", sync_mode);
    }
}

#[tokio::test]
async fn format_marker_is_reported() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");

    // A new database is created in format 2.
    let format2 = FormatMarker { format_version: 2, min_reader_version: 2 };
    assert_eq!(FormatMarker::for_new_database(StorageOptions::default().new_database_format), format2);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.format(), format2);
    drop(db);

    // The same marker the low-level storage reports, and it is stable.
    let storage = RocksDBStorage::new(&path).unwrap();
    assert_eq!(storage.format(), format2);
    drop(storage);
    assert_eq!(Database::open(&path).unwrap().format(), format2);

    // Format 1 when it is asked for, and from then on whatever is asked for.
    let path = dir.path().join("format1");
    let format1 = FormatMarker { format_version: 1, min_reader_version: 1 };
    assert_eq!(format1, FormatMarker::CURRENT);
    let options = StorageOptions { new_database_format: 1, ..StorageOptions::default() };
    let db = Database::open_with_options(&path, &options).unwrap();
    assert_eq!(db.format(), format1);
    db.set("k", "v").await.unwrap();
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.format(), format1);
    assert_eq!(db.get("k").await.unwrap().as_deref(), Some("v"));
    drop(db);
    let storage = RocksDBStorage::new(&path).unwrap();
    assert_eq!(storage.format(), format1);
}

#[tokio::test]
async fn flush_writes_table_files() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let db = Database::open(&path).unwrap();
    let table_files = || {
        std::fs::read_dir(&path)
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().path().extension().is_some_and(|ext| ext == "sst"))
            .count()
    };

    db.set("k", "v").await.unwrap();
    let before = table_files();
    db.flush().await.unwrap();
    assert!(table_files() > before, "flush() did not write the memtable to a table file");

    // Flushing with nothing new to write is fine, and the handle still works.
    db.flush().await.unwrap();
    assert_eq!(db.get("k").await.unwrap().as_deref(), Some("v"));
}

#[tokio::test]
async fn backup_writes_an_openable_snapshot() {
    let dir = TempDir::new().unwrap();
    let backups = dir.path().join("snapshots");
    let options = StorageOptions { backup_dir: Some(backups.clone()), ..StorageOptions::default() };
    let db = Database::open_with_options(dir.path().join("db"), &options).unwrap();
    db.set("k", "before").await.unwrap();

    let written = db.backup(Some("first")).await.unwrap();
    assert_eq!(std::path::Path::new(&written), backups.join("first"));
    db.set("k", "after").await.unwrap();

    // The snapshot is a database of its own, holding the state at backup time.
    let snapshot = Database::open(&written).unwrap();
    assert_eq!(snapshot.get("k").await.unwrap().as_deref(), Some("before"));
    assert_eq!(snapshot.format(), db.format());
    assert_eq!(db.get("k").await.unwrap().as_deref(), Some("after"));

    assert_command_error(db.backup(Some("first")).await, "already exists");
    assert_command_error(db.backup(Some("../escape")).await, "Invalid backup name");
    // The command form goes to the same place.
    let by_command = db.execute(Request::Backup { name: Some(key("second")) }).await.unwrap();
    assert_eq!(by_command, string(backups.join("second").to_str().unwrap()));
    // Without a name one is chosen.
    let unnamed = db.backup(None).await.unwrap();
    assert!(std::path::Path::new(&unnamed).starts_with(&backups));
    assert!(std::path::Path::new(&unnamed).is_dir());
}

#[tokio::test]
async fn default_backup_directory_is_next_to_the_database() {
    let dir = TempDir::new().unwrap();
    let db = Database::open(dir.path().join("db")).unwrap();
    db.set("k", "v").await.unwrap();

    let written = db.backup(Some("snap")).await.unwrap();
    assert_eq!(std::path::Path::new(&written), dir.path().join("db-backups").join("snap"));
}

#[tokio::test]
async fn opening_an_open_directory_fails_without_panicking() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let db = Database::open(&path).unwrap();
    db.set("k", "v").await.unwrap();

    for _ in 0..2 {
        match Database::open(&path) {
            Err(DiskDBError::Database(message)) => {
                assert!(message.contains("already open"), "unhelpful message: {}", message)
            }
            Err(other) => panic!("expected a database error, got {:?}", other),
            Ok(_) => panic!("the directory was opened twice"),
        }
    }

    // The first handle is unaffected, and the directory opens again once
    // it is closed.
    assert_eq!(db.get("k").await.unwrap().as_deref(), Some("v"));
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.get("k").await.unwrap().as_deref(), Some("v"));
}

#[test]
fn works_from_synchronous_code_on_either_runtime() {
    let dir = TempDir::new().unwrap();
    // Opening needs no runtime.
    let options = StorageOptions { sync_mode: SyncMode::Always, ..StorageOptions::default() };
    let db = Database::open_with_options(dir.path().join("db"), &options).unwrap();

    // Synced writes, flush and backup use the blocking pool, which both
    // kinds of runtime have.
    let current_thread = tokio::runtime::Builder::new_current_thread().build().unwrap();
    current_thread.block_on(db.set("k", "v")).unwrap();
    assert_eq!(current_thread.block_on(db.incr("n")).unwrap(), 1);
    current_thread.block_on(db.flush()).unwrap();
    current_thread.block_on(db.backup(Some("one"))).unwrap();
    drop(current_thread);

    let multi_thread = tokio::runtime::Builder::new_multi_thread().worker_threads(2).build().unwrap();
    assert_eq!(multi_thread.block_on(db.get("k")).unwrap().as_deref(), Some("v"));
    assert_eq!(multi_thread.block_on(db.incr("n")).unwrap(), 2);
    multi_thread.block_on(db.flush()).unwrap();
    multi_thread.block_on(db.backup(Some("two"))).unwrap();
}

// ---------------------------------------------------------------------------
// Sharing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn clones_share_state() {
    let (_dir, db) = open();
    let clone = db.clone();

    db.set("k", "from-original").await.unwrap();
    assert_eq!(clone.get("k").await.unwrap().as_deref(), Some("from-original"));
    clone.rpush("list", &["from-clone"]).await.unwrap();
    assert_eq!(db.lrange("list", 0, -1).await.unwrap(), ["from-clone"]);

    // A clone moved to another task, outliving the original handle.
    drop(db);
    let moved = clone.clone();
    tokio::spawn(async move { moved.incr("n").await }).await.unwrap().unwrap();
    assert_eq!(clone.get("n").await.unwrap().as_deref(), Some("1"));
}

/// Synced writes: every `INCR` then waits for the disk between its read and
/// its write, so updates are lost on nearly every round unless the callers
/// are serialized by a shared lock.
fn synced() -> StorageOptions {
    StorageOptions { sync_mode: SyncMode::Always, ..StorageOptions::default() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_incr_on_clones_loses_nothing() {
    const TASKS: usize = 8;
    const PER_TASK: usize = 25;

    for options in [StorageOptions::default(), synced()] {
        let dir = TempDir::new().unwrap();
        let db = Database::open_with_options(dir.path().join("db"), &options).unwrap();

        let mut tasks = Vec::new();
        for task in 0..TASKS {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                for i in 0..PER_TASK {
                    // Alternate the entry points; they share one lock table.
                    match (task + i) % 3 {
                        0 => drop(db.incr("counter").await.unwrap()),
                        1 => drop(db.execute(Request::Incr { key: key("counter") }).await.unwrap()),
                        _ => drop(db.execute_str("INCR counter").await.unwrap()),
                    }
                    db.rpush("log", &["entry"]).await.unwrap();
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }

        let total = (TASKS * PER_TASK) as i64;
        assert_eq!(db.get("counter").await.unwrap(), Some(total.to_string()), "{}", options.sync_mode);
        assert_eq!(db.lrange("log", 0, -1).await.unwrap().len(), TASKS * PER_TASK, "{}", options.sync_mode);
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Basic,
    Optimized,
}

/// Start a server of the given kind that shares `db`'s executor, on a port
/// assigned by the operating system. The listener is bound before this
/// returns.
async fn serve(db: &Database, kind: Kind) -> (u16, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<diskdb::Result<()>>) {
    let config = Config { server_port: 0, ..Config::default() };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let shutdown = async move {
        let _ = stopped.await;
    };
    match kind {
        Kind::Basic => {
            let bound = db.server(config).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            (port, stop, tokio::spawn(bound.serve_with_shutdown(shutdown)))
        }
        Kind::Optimized => {
            let bound = db.optimized_server(config).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            (port, stop, tokio::spawn(bound.serve_with_shutdown(shutdown)))
        }
    }
}

struct Client {
    stream: BufReader<TcpStream>,
}

impl Client {
    async fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        Self { stream: BufReader::new(stream) }
    }

    async fn command(&mut self, command: &str) -> String {
        self.stream.get_mut().write_all(format!("{}\n", command).as_bytes()).await.unwrap();
        let mut line = String::new();
        let read = timeout(IO_TIMEOUT, self.stream.read_line(&mut line))
            .await
            .expect("timed out waiting for a reply")
            .unwrap();
        assert!(read > 0, "server closed the connection");
        line.trim_end().to_string()
    }
}

async fn check_incr_shared_with_server(kind: Kind) {
    const EMBEDDED_TASKS: usize = 4;
    const CLIENTS: usize = 4;
    const PER_CALLER: usize = 25;

    let dir = TempDir::new().unwrap();
    let db = Database::open_with_options(dir.path().join("db"), &synced()).unwrap();
    let (port, stop, server) = serve(&db, kind).await;

    let mut callers = Vec::new();
    for _ in 0..EMBEDDED_TASKS {
        let db = db.clone();
        callers.push(tokio::spawn(async move {
            for _ in 0..PER_CALLER {
                db.incr("shared").await.unwrap();
            }
        }));
    }
    for _ in 0..CLIENTS {
        let mut client = Client::connect(port).await;
        callers.push(tokio::spawn(async move {
            for _ in 0..PER_CALLER {
                let reply = client.command("INCR shared").await;
                assert!(reply.parse::<i64>().is_ok(), "unexpected reply to INCR: {:?}", reply);
            }
        }));
    }
    for caller in callers {
        caller.await.unwrap();
    }

    let total = ((EMBEDDED_TASKS + CLIENTS) * PER_CALLER).to_string();
    // Both sides see every increment.
    assert_eq!(db.get("shared").await.unwrap(), Some(total.clone()), "{:?}", kind);
    assert_eq!(Client::connect(port).await.command("GET shared").await, total, "{:?}", kind);

    // Stopping the server leaves the embedded handle usable.
    stop.send(()).unwrap();
    timeout(IO_TIMEOUT, server).await.expect("server did not stop").unwrap().unwrap();
    assert_eq!(db.incr("shared").await.unwrap().to_string(), ((EMBEDDED_TASKS + CLIENTS) * PER_CALLER + 1).to_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incr_from_embedded_handle_and_server_clients_loses_nothing() {
    check_incr_shared_with_server(Kind::Basic).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incr_from_embedded_handle_and_optimized_server_clients_loses_nothing() {
    check_incr_shared_with_server(Kind::Optimized).await;
}

#[tokio::test]
async fn server_and_embedded_handle_see_each_others_writes() {
    let (_dir, db) = open();
    let (port, stop, server) = serve(&db, Kind::Basic).await;
    let mut client = Client::connect(port).await;

    db.set("from-embedded", "1").await.unwrap();
    assert_eq!(client.command("GET from-embedded").await, "1");
    assert_eq!(client.command("RPUSH from-client a b").await, "2");
    assert_eq!(db.lrange("from-client", 0, -1).await.unwrap(), ["a", "b"]);

    // A server built from the executor directly shares it as well.
    let config = Config { server_port: 0, ..Config::default() };
    let second = diskdb::Server::with_executor(config, db.executor()).unwrap().bind().await.unwrap();
    let second_port = second.local_addr().unwrap().port();
    let second = tokio::spawn(second.serve());
    assert_eq!(Client::connect(second_port).await.command("LLEN from-client").await, "2");
    second.abort();

    drop(client);
    stop.send(()).unwrap();
    timeout(IO_TIMEOUT, server).await.expect("server did not stop").unwrap().unwrap();
}

// ---------------------------------------------------------------------------
// Stream IDs, DEL counting and NaN scores
// ---------------------------------------------------------------------------

fn xadd(stream: &str, id: &str) -> Request {
    Request::XAdd { key: key(stream), id: key(id), fields: vec![(key("f"), key("v"))] }
}

fn stream_id(reply: Response) -> (u64, u64) {
    match reply {
        Response::String(Some(id)) => {
            let (ms, seq) = id.split_once('-').unwrap_or_else(|| panic!("not <ms>-<seq>: {:?}", id));
            (ms.parse().unwrap(), seq.parse().unwrap())
        }
        other => panic!("not an ID: {:?}", other),
    }
}

#[tokio::test]
async fn stream_ids_follow_the_redis_rule() {
    let (_dir, db) = open();
    const TOO_SMALL: &str = "ERR The ID specified in XADD is equal or smaller than the target stream top item";
    const INVALID: &str = "ERR Invalid stream ID specified as stream command argument";

    // Automatic IDs are `<ms>-<seq>` from the system clock and always rise.
    let first = stream_id(db.execute(xadd("auto", "*")).await.unwrap());
    let second = stream_id(db.execute_str("XADD auto * f v").await.unwrap());
    let third = stream_id(db.execute(xadd("auto", "*")).await.unwrap());
    assert!(first < second && second < third, "{:?} {:?} {:?}", first, second, third);
    assert!(first.0 > 1_600_000_000_000, "{:?}", first);

    assert_eq!(db.execute(xadd("s", "5")).await.unwrap(), string("5-0"));
    assert_eq!(db.execute(xadd("s", "5-*")).await.unwrap(), string("5-1"));
    assert_eq!(db.execute_str("XADD s 5-* f v").await.unwrap(), string("5-2"));
    assert_eq!(db.execute(xadd("s", "007-01")).await.unwrap(), string("7-1"));
    assert_eq!(db.execute(xadd("s", "+8-+0")).await.unwrap(), string("8-0"));
    assert_command_error(db.execute(xadd("s", "8-0")).await, TOO_SMALL);
    assert_command_error(db.execute(xadd("s", "7-5")).await, TOO_SMALL);
    assert_command_error(db.execute(xadd("s", "7-*")).await, TOO_SMALL);
    assert_command_error(db.execute_str("XADD s 8 f v").await, TOO_SMALL);
    assert_command_error(db.execute(xadd("s", "0-0")).await, "ERR The ID specified in XADD must be greater than 0-0");
    for invalid in ["", "free form", "abc", "5-", "-5", "1-2-3", " 9-1", "9-1\n", "18446744073709551616-0"] {
        assert_command_error(db.execute(xadd("s", invalid)).await, INVALID);
        assert_command_error(db.execute(xadd("nothing", invalid)).await, INVALID);
    }
    assert_eq!(db.key_type("nothing").await.unwrap(), None);

    // The last sequence number of a millisecond, then `*`.
    assert_eq!(
        db.execute(xadd("o", "99999999999999-18446744073709551615")).await.unwrap(),
        string("99999999999999-18446744073709551615")
    );
    assert_eq!(db.execute(xadd("o", "*")).await.unwrap(), string("100000000000000-0"));
    assert_eq!(
        db.execute(xadd("o", "18446744073709551615-18446744073709551615")).await.unwrap(),
        string("18446744073709551615-18446744073709551615")
    );
    assert_command_error(db.execute(xadd("o", "*")).await, "ERR The stream has exhausted the last possible ID");

    let xrange = |start: &str, end: &str| Request::XRange { key: key("s"), start: key(start), end: key(end), count: None };
    assert_eq!(
        db.execute(xrange("-", "+")).await.unwrap(),
        strings(&["5-0", "f", "v", "5-1", "f", "v", "5-2", "f", "v", "7-1", "f", "v", "8-0", "f", "v"])
    );
    assert_eq!(db.execute(xrange("5-2", "7")).await.unwrap(), strings(&["5-2", "f", "v", "7-1", "f", "v"]));
    assert_eq!(db.execute_str("XRANGE s 6 +").await.unwrap(), strings(&["7-1", "f", "v", "8-0", "f", "v"]));
    assert_command_error(db.execute(xrange("x", "+")).await, INVALID);
    assert_command_error(db.execute(xrange("-", "")).await, INVALID);
    assert_command_error(db.execute_str("XRANGE nothing - 5-*").await, INVALID);
    assert_eq!(db.execute_str("XLEN s").await.unwrap(), Response::Integer(5));
}

#[tokio::test]
async fn del_counts_a_repeated_key_once() {
    let (_dir, db) = open();
    db.set("a", "1").await.unwrap();
    db.set("b", "1").await.unwrap();
    assert_eq!(db.execute(Request::Exists { keys: vec![key("a"), key("a")] }).await.unwrap(), Response::Integer(2));
    assert_eq!(db.execute(Request::Del { keys: vec![key("a"), key("a")] }).await.unwrap(), Response::Integer(1));
    assert_eq!(db.execute(Request::Del { keys: vec![key("a"), key("a")] }).await.unwrap(), Response::Integer(0));
    db.set("a", "1").await.unwrap();
    assert_eq!(db.execute_str("EXISTS b a b").await.unwrap(), Response::Integer(3));
    assert_eq!(db.execute_str("DEL b a b nothing a").await.unwrap(), Response::Integer(2));
    assert!(!db.exists("a").await.unwrap() && !db.exists("b").await.unwrap());
}

#[tokio::test]
async fn nan_scores_are_refused_on_every_path() {
    let (_dir, db) = open();
    const NOT_A_FLOAT: &str = "ERR value is not a valid float";
    assert_command_error(db.zadd("z", f64::NAN, "m").await, NOT_A_FLOAT);
    assert_command_error(db.zadd("z", -f64::NAN, "m").await, NOT_A_FLOAT);
    let members = vec![(1.0, key("a")), (f64::NAN, key("m"))];
    assert_command_error(db.execute(Request::ZAdd { key: key("z"), members }).await, NOT_A_FLOAT);
    assert_command_error(db.execute_str("ZADD z nan m").await, NOT_A_FLOAT);
    assert_command_error(db.execute_str("ZADD z 1 a NaN m").await, NOT_A_FLOAT);
    assert_eq!(db.key_type("z").await.unwrap(), None);

    assert!(db.zadd("z", f64::INFINITY, "top").await.unwrap());
    assert!(db.zadd("z", f64::NEG_INFINITY, "bottom").await.unwrap());
    assert_eq!(db.execute_str("ZADD z inf top2 -inf bottom2").await.unwrap(), Response::Integer(2));
    assert_eq!(db.zscore("z", "top").await.unwrap(), Some(f64::INFINITY));
    assert_eq!(db.zscore("z", "bottom").await.unwrap(), Some(f64::NEG_INFINITY));
    assert_eq!(db.zrange("z", 0, -1).await.unwrap(), ["bottom", "bottom2", "top", "top2"]);

    // Format 2, which this database is in, has no encoding for a NaN score:
    // the storage layer refuses one as well, and stores nothing.
    assert_eq!(db.format(), FormatMarker { format_version: 2, min_reader_version: 2 });
    let stored = diskdb::data_types::DataType::SortedSet([(key("old"), f64::NAN)].into_iter().collect());
    let refused = db.storage().set("legacy", stored.clone()).await.unwrap_err().to_string();
    assert!(refused.contains("Storage format 2 cannot store a NaN score"), "{}", refused);
    assert_eq!(db.key_type("legacy").await.unwrap(), None);

    // A NaN stored by an earlier version, which can only be in a format-1
    // database, is still readable, and a new one is refused there too.
    let dir = TempDir::new().unwrap();
    let options = StorageOptions { new_database_format: 1, ..StorageOptions::default() };
    let db = Database::open_with_options(dir.path().join("db"), &options).unwrap();
    assert_eq!(db.format(), FormatMarker { format_version: 1, min_reader_version: 1 });
    db.storage().set("legacy", stored).await.unwrap();
    assert!(db.zscore("legacy", "old").await.unwrap().is_some_and(f64::is_nan));
    assert_eq!(db.zrange("legacy", 0, -1).await.unwrap(), ["old"]);
    assert_command_error(db.zadd("legacy", f64::NAN, "m").await, NOT_A_FLOAT);
    assert_command_error(db.execute_str("ZADD legacy nan m").await, NOT_A_FLOAT);
    assert_eq!(db.zrange("legacy", 0, -1).await.unwrap(), ["old"]);
}

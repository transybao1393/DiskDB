//! A stream entry's fields are an ordered list: `XRANGE` returns them in
//! the order `XADD` was given them, repeats included, in both storage
//! formats, through a migration in either direction, and for format-1
//! values written before fields were ordered.

use diskdb::config::SyncMode;
use diskdb::data_types::{DataType, StreamEntry};
use diskdb::protocol::{Request, Response};
use diskdb::storage::migrate::digest::MigrationDigest;
use diskdb::storage::migrate::{check_database, migrate, MigrateOptions};
use diskdb::storage::rocksdb_storage::StorageOptions;
use diskdb::Database;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

/// Format 1, format 2 inline, and format 2 with one record per entry.
const LAYOUTS: [(u32, usize); 3] = [(1, 128), (2, 128), (2, 1)];

fn options(format: u32, inline_max_entries: usize) -> StorageOptions {
    StorageOptions { new_database_format: format, inline_max_entries, sync_mode: SyncMode::No, ..StorageOptions::default() }
}

fn open(path: &Path, format: u32, inline_max_entries: usize) -> Database {
    Database::open_with_options(path, &options(format, inline_max_entries)).unwrap()
}

fn digest_database(path: &Path) -> MigrationDigest {
    let outcome = check_database(path).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.problems);
    outcome.digest
}

fn strings(values: &[&str]) -> Response {
    Response::Array(values.iter().map(|value| Response::String(Some(value.to_string()))).collect())
}

fn pairs(fields: &[(&str, &str)]) -> Vec<(String, String)> {
    fields.iter().map(|(field, value)| (field.to_string(), value.to_string())).collect()
}

async fn add_sample(db: &Database) {
    // Line protocol.
    db.execute_str("XADD sf 1-1 z 1 a 2 m 3 b 4").await.unwrap();
    // A second entry, so that the per-element layout converts.
    db.execute_str("XADD sf 2-1 k v").await.unwrap();
    // A field named twice, three times, and with the same value.
    db.execute(Request::XAdd { key: "x3".into(), id: "1-1".into(), fields: pairs(&[("f", "v"), ("f", "v2")]) }).await.unwrap();
    db.execute(Request::XAdd {
        key: "x3".into(),
        id: "1-2".into(),
        fields: pairs(&[("b", "1"), ("a", "2"), ("b", "3"), ("b", "1"), ("", "")]),
    })
    .await
    .unwrap();
    // RESP arguments.
    let args = ["XADD", "x3", "1-3", "q", "two words", "p", ""].iter().map(|arg| arg.as_bytes().to_vec()).collect();
    db.execute(Request::from_resp_args(args).unwrap()).await.unwrap();
}

async fn check_sample(db: &Database, what: &str) {
    // More than once: the order must not depend on the call.
    for _ in 0..3 {
        assert_eq!(
            db.execute_str("XRANGE sf - +").await.unwrap(),
            strings(&["1-1", "z", "1", "a", "2", "m", "3", "b", "4", "2-1", "k", "v"]),
            "{}",
            what
        );
        assert_eq!(
            db.execute_str("XRANGE x3 - +").await.unwrap(),
            strings(&[
                "1-1", "f", "v", "f", "v2", "1-2", "b", "1", "a", "2", "b", "3", "b", "1", "", "", "1-3", "q", "two words", "p", ""
            ]),
            "{}",
            what
        );
        assert_eq!(
            db.execute_str("XRANGE x3 1-2 1-2 COUNT 1").await.unwrap(),
            strings(&["1-2", "b", "1", "a", "2", "b", "3", "b", "1", "", ""]),
            "{}",
            what
        );
    }
    let Some(DataType::Stream(entries)) = db.storage().get("x3").await.unwrap() else {
        panic!("{}: x3 is not a stream", what);
    };
    assert_eq!(entries[0].fields, pairs(&[("f", "v"), ("f", "v2")]), "{}", what);
    assert_eq!(entries[1].fields, pairs(&[("b", "1"), ("a", "2"), ("b", "3"), ("b", "1"), ("", "")]), "{}", what);
}

#[tokio::test]
async fn xrange_returns_fields_as_written() {
    for (format, inline_max_entries) in LAYOUTS {
        let what = format!("format {} with at most {} inline entries", format, inline_max_entries);
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        {
            let db = open(&path, format, inline_max_entries);
            add_sample(&db).await;
            check_sample(&db, &what).await;
            db.flush().await.unwrap();
        }
        // The checker of each format finds nothing wrong with repeats.
        digest_database(&path);
        let db = open(&path, format, inline_max_entries);
        check_sample(&db, &format!("{} after reopening", what)).await;
    }
}

/// `Storage::set` with a whole stream keeps the order too.
#[tokio::test]
async fn a_stream_stored_whole_keeps_its_field_order() {
    for (format, inline_max_entries) in LAYOUTS {
        let dir = TempDir::new().unwrap();
        let db = open(&dir.path().join("db"), format, inline_max_entries);
        let entry = |id: &str, fields: &[(&str, &str)]| StreamEntry {
            id: id.to_string(),
            timestamp: UNIX_EPOCH + Duration::from_millis(5),
            fields: pairs(fields),
        };
        let stream = vec![entry("5-1", &[("z", "1"), ("a", "2"), ("z", "3")]), entry("5-2", &[("b", ""), ("a", "")])];
        db.storage().set("s", DataType::Stream(stream.clone())).await.unwrap();
        assert_eq!(
            db.execute_str("XRANGE s - +").await.unwrap(),
            strings(&["5-1", "z", "1", "a", "2", "z", "3", "5-2", "b", "", "a", ""]),
            "format {}",
            format
        );
        let Some(DataType::Stream(read)) = db.storage().get("s").await.unwrap() else { panic!("not a stream") };
        let fields = |entries: &[StreamEntry]| entries.iter().map(|entry| entry.fields.clone()).collect::<Vec<_>>();
        assert_eq!(fields(&read), fields(&stream), "format {}", format);
    }
}

// ---------------------------------------------------------------------------
// Format 1 on disk
// ---------------------------------------------------------------------------

/// What the previous release stored: the same struct with a map of fields.
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
struct OldStreamEntry {
    id: String,
    timestamp: SystemTime,
    fields: HashMap<String, String>,
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
enum OldRepr {
    String(String),
    List(Vec<String>),
    Set(std::collections::HashSet<String>),
    Hash(HashMap<String, String>),
    SortedSet(std::collections::BTreeMap<String, f64>),
    Json(String),
    Stream(Vec<OldStreamEntry>),
}

/// The bytes of a format-1 stream with one entry `7-1` at time 0 whose
/// fields are `z=1`, `a=2`, `z=3`, written out by hand: the enum tag, the
/// entry count, the ID, the time, the field count, the pairs.
fn handwritten_stream() -> Vec<u8> {
    fn string(out: &mut Vec<u8>, text: &str) {
        out.extend_from_slice(&(text.len() as u64).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    }
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&6u32.to_le_bytes());
    bytes.extend_from_slice(&1u64.to_le_bytes());
    string(&mut bytes, "7-1");
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&3u64.to_le_bytes());
    for (field, value) in [("z", "1"), ("a", "2"), ("z", "3")] {
        string(&mut bytes, field);
        string(&mut bytes, value);
    }
    bytes
}

#[test]
fn format_1_bytes_of_a_stream_are_unchanged() {
    // What this build writes is exactly the hand-written layout.
    let entry = StreamEntry { id: "7-1".into(), timestamp: UNIX_EPOCH, fields: pairs(&[("z", "1"), ("a", "2"), ("z", "3")]) };
    let written = bincode::serialize(&DataType::Stream(vec![entry.clone()])).unwrap();
    assert_eq!(written, handwritten_stream());
    assert_eq!(bincode::deserialize::<DataType>(&handwritten_stream()).unwrap(), DataType::Stream(vec![entry]));

    // What the previous release wrote, with its map of fields, is read
    // with the pairs in the order they are in the bytes.
    let old_entry = |fields: &[(&str, &str)]| OldStreamEntry {
        id: "9-1".into(),
        timestamp: UNIX_EPOCH + Duration::new(12, 345),
        fields: fields.iter().map(|(field, value)| (field.to_string(), value.to_string())).collect(),
    };
    let names: Vec<String> = (0..40).map(|n| format!("field{}", n)).collect();
    let many: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "v")).collect();
    for fields in [&[][..], &[("only", "one")][..], &many[..]] {
        let old = old_entry(fields);
        let old_bytes = bincode::serialize(&OldRepr::Stream(vec![old])).unwrap();
        let Ok(DataType::Stream(read)) = bincode::deserialize::<DataType>(&old_bytes) else { panic!("does not decode") };
        assert_eq!(read[0].id, "9-1");
        assert_eq!(read[0].timestamp, UNIX_EPOCH + Duration::new(12, 345));
        // The stored order is the order of the bytes: writing it back
        // gives the same bytes, and the old struct reads them.
        assert_eq!(bincode::serialize(&DataType::Stream(read.clone())).unwrap(), old_bytes);
        let mut sorted = read[0].fields.clone();
        sorted.sort();
        let mut expected = pairs(fields);
        expected.sort();
        assert_eq!(sorted, expected);
    }

    // The previous release reads what this build writes, as long as no
    // field is named twice (its map keeps the last value of a repeat).
    let new_bytes = bincode::serialize(&DataType::Stream(vec![StreamEntry {
        id: "9-1".into(),
        timestamp: UNIX_EPOCH,
        fields: pairs(&[("z", "1"), ("a", "2")]),
    }]))
    .unwrap();
    let OldRepr::Stream(old) = bincode::deserialize::<OldRepr>(&new_bytes).unwrap() else { panic!("not a stream") };
    assert_eq!(old[0].fields, HashMap::from([("z".to_string(), "1".to_string()), ("a".to_string(), "2".to_string())]));
}

/// A format-1 value put into the database as raw bytes, as an older build
/// left it, is returned in its stored order, the same on every call, and
/// keeps that order when the stream is written to again.
#[tokio::test]
async fn a_legacy_format_1_entry_is_returned_in_its_stored_order() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    {
        let db = open(&path, 1, 128);
        db.set("other", "x").await.unwrap();
        db.flush().await.unwrap();
    }
    {
        let raw = rocksdb::DB::open_default(&path).unwrap();
        raw.put(b"legacy", handwritten_stream()).unwrap();
        raw.flush().unwrap();
    }
    let db = open(&path, 1, 128);
    let expected = strings(&["7-1", "z", "1", "a", "2", "z", "3"]);
    for _ in 0..5 {
        assert_eq!(db.execute_str("XRANGE legacy - +").await.unwrap(), expected);
    }
    db.execute_str("XADD legacy 8-1 y 1 b 2").await.unwrap();
    assert_eq!(
        db.execute_str("XRANGE legacy - +").await.unwrap(),
        strings(&["7-1", "z", "1", "a", "2", "z", "3", "8-1", "y", "1", "b", "2"])
    );
}

// ---------------------------------------------------------------------------
// Migration and the content digest
// ---------------------------------------------------------------------------

#[tokio::test]
async fn migration_keeps_field_order_and_the_digest_depends_on_it() {
    for (format, inline_max_entries) in LAYOUTS {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        {
            let db = open(&path, format, inline_max_entries);
            add_sample(&db).await;
            db.flush().await.unwrap();
        }
        let before = digest_database(&path);
        let other = if format == 1 { 2 } else { 1 };
        let mut migrate_options = MigrateOptions::to(other);
        migrate_options.inline_max_entries = inline_max_entries;
        assert!(migrate(&path, &migrate_options).unwrap().status.is_success());
        assert_eq!(digest_database(&path), before, "format {} to {}", format, other);
        {
            let db = open(&path, other, inline_max_entries);
            assert_eq!(db.format().format_version, other);
            check_sample(&db, &format!("migrated from format {} to {}", format, other)).await;
        }
        migrate_options.target_format = format;
        assert!(migrate(&path, &migrate_options).unwrap().status.is_success());
        assert_eq!(digest_database(&path), before, "format {} and back", format);
        let db = open(&path, format, inline_max_entries);
        check_sample(&db, &format!("migrated from format {} and back", format)).await;
    }

    // The digest of the same pairs in another order, or without a repeat,
    // is another digest; in both formats the same one.
    let mut digests = Vec::new();
    for fields in [&[("a", "1"), ("b", "2")][..], &[("b", "2"), ("a", "1")][..], &[("a", "1"), ("b", "2"), ("a", "1")][..]] {
        let mut of_formats = Vec::new();
        for (format, inline_max_entries) in LAYOUTS {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("db");
            {
                let db = open(&path, format, inline_max_entries);
                for id in ["1-1", "1-2"] {
                    db.execute(Request::XAdd { key: "s".into(), id: id.into(), fields: pairs(fields) }).await.unwrap();
                }
                db.flush().await.unwrap();
            }
            of_formats.push(digest_database(&path));
        }
        assert!(of_formats.iter().all(|digest| *digest == of_formats[0]), "{:?}: {:?}", fields, of_formats);
        digests.push(of_formats[0]);
    }
    assert_ne!(digests[0], digests[1], "the digest must depend on field order");
    assert_ne!(digests[0], digests[2]);
    assert_ne!(digests[1], digests[2]);
}

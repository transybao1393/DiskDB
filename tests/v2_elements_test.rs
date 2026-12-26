//! Per-element collections of storage format 2: sets and hashes stored as
//! one record per member or field.
//!
//! What is here:
//!
//! - golden bytes for the element, directory, graveyard and collection ID
//!   records and for the per-element headers (specification section 23);
//! - every set and hash command in both encodings, against format 1;
//! - the thresholds, exactly, and the rule that a collection never goes back
//!   to the inline encoding;
//! - removal of a whole collection by DEL, SET, the `Storage` methods and
//!   expiry;
//! - the bounds of scans inside a collection;
//! - the collection ID allocator across reopens and crashes;
//! - the consistency checker, one violation at a time;
//! - BACKUP, the embedded API, the sync modes, concurrent readers, and a
//!   real server killed with SIGKILL.

use diskdb::clock::ManualClock;
use diskdb::commands::CommandExecutor;
use diskdb::config::SyncMode;
use diskdb::data_types::DataType;
use diskdb::protocol::{Request, Response};
use diskdb::storage::format::FORMAT_MARKER_KEY;
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::v2::check::{self, CheckReport};
use diskdb::storage::v2::cid::{decode_next_cid, encode_next_cid, CidAllocator, CID_BLOCK, FIRST_CID};
use diskdb::storage::v2::elements::PartScan;
use diskdb::storage::v2::header::{
    per_element_record, CountedBody, Header, ListBody, PerElementBody, StreamBody, ValueType,
};
use diskdb::storage::v2::keys::{self, KeyClass};
use diskdb::storage::v2::{DEFAULT_INLINE_MAX_BYTES, DEFAULT_INLINE_MAX_ENTRIES};
use diskdb::storage::Storage;
use diskdb::Database;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

mod common;

const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";
const DEADLINE: Duration = Duration::from_secs(60);

type Records = Vec<(Vec<u8>, Vec<u8>)>;

/// Bytes from hex text; spaces are ignored.
fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    assert!(digits.len().is_multiple_of(2), "odd number of hex digits in {:?}", text);
    digits
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn options(format: u32, entries: usize, bytes: usize) -> StorageOptions {
    StorageOptions {
        new_database_format: format,
        inline_max_entries: entries,
        inline_max_bytes: bytes,
        block_cache_bytes: 8 * 1024 * 1024,
        background_threads: 2,
        sync_mode: SyncMode::No,
        ..StorageOptions::default()
    }
}

/// Open the database directly, the way a tool with no knowledge of DiskDB would.
fn raw_open(path: &Path) -> rocksdb::DB {
    let mut options = rocksdb::Options::default();
    options.create_if_missing(true);
    rocksdb::DB::open(&options, path).unwrap()
}

fn dump_of(db: &rocksdb::DB) -> Records {
    db.iterator(rocksdb::IteratorMode::Start)
        .map(|entry| entry.map(|(key, value)| (key.to_vec(), value.to_vec())).unwrap())
        .collect()
}

/// A database in a temporary directory, with a clock the test sets.
struct Db {
    // Declared first so the database closes before its directory goes.
    open: Option<(Arc<RocksDBStorage>, CommandExecutor)>,
    clock: Arc<ManualClock>,
    options: StorageOptions,
    path: PathBuf,
    _dir: TempDir,
}

impl Db {
    /// A new format-2 database that keeps a collection inline up to
    /// `entries` entries and `bytes` bytes.
    fn new(entries: usize, bytes: usize) -> Db {
        Db::with(options(2, entries, bytes))
    }

    /// A new format-2 database with the default thresholds.
    fn with_defaults() -> Db {
        Db::new(DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES)
    }

    fn format1() -> Db {
        Db::with(options(1, DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES))
    }

    fn with(options: StorageOptions) -> Db {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let mut db = Db { open: None, clock: Arc::new(ManualClock::new(0)), options, path, _dir: dir };
        db.reopen();
        db
    }

    fn close(&mut self) {
        self.open = None;
    }

    fn reopen(&mut self) {
        self.close();
        let storage = Arc::new(RocksDBStorage::with_options(&self.path, &self.options).unwrap());
        let executor = CommandExecutor::with_clock(storage.clone(), self.clock.clone());
        self.open = Some((storage, executor));
    }

    /// Close, change the thresholds and open again.
    fn reopen_with_thresholds(&mut self, entries: usize, bytes: usize) {
        self.options.inline_max_entries = entries;
        self.options.inline_max_bytes = bytes;
        self.reopen();
    }

    fn storage(&self) -> &Arc<RocksDBStorage> {
        &self.open.as_ref().expect("the database is open").0
    }

    /// Run a request. An `Err` becomes the error reply a client would see.
    async fn run(&self, request: Request) -> Response {
        let (_, executor) = self.open.as_ref().expect("the database is open");
        match executor.execute(request).await {
            Ok(reply) => reply,
            Err(e) => Response::Error(e.to_string()),
        }
    }

    /// Run a command written as text with the server's parser.
    async fn cmd(&self, line: &str) -> Response {
        match Request::parse(line) {
            Ok(request) => self.run(request).await,
            Err(e) => Response::Error(e.to_string()),
        }
    }

    /// Work on the stored records behind DiskDB's back: the database is
    /// closed, opened directly, and opened by DiskDB again afterwards.
    fn raw<T>(&mut self, work: impl FnOnce(&rocksdb::DB) -> T) -> T {
        self.close();
        let result = work(&raw_open(&self.path));
        self.reopen();
        result
    }

    /// Every stored record. The database is closed and opened again, which
    /// starts a new block of collection IDs.
    fn dump(&mut self) -> Records {
        self.raw(dump_of)
    }

    /// Run the consistency checker and insist that it finds nothing.
    fn check(&self) -> CheckReport {
        let report = self.storage().check().unwrap().expect("a format-2 database has a checker");
        assert!(report.is_clean(), "{:#?}", report.problems);
        report
    }

    /// The per-element collection stored at `key`, from the checker's report.
    fn collection(&self, key: &str) -> Option<PerElementBody> {
        self.check().collections.iter().find(|collection| collection.key == key.as_bytes()).map(|collection| collection.body)
    }

    /// The collection ID of the per-element collection at `key`.
    fn cid(&self, key: &str) -> u64 {
        self.collection(key).unwrap_or_else(|| panic!("{:?} is not stored per element", key)).cid()
    }

    fn is_per_element(&self, key: &str) -> bool {
        self.collection(key).is_some()
    }
}

fn text(value: &str) -> Response {
    Response::String(Some(value.to_string()))
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn sadd(key: &str, members: &[&str]) -> Request {
    Request::SAdd { key: key.to_string(), members: strings(members) }
}

fn srem(key: &str, members: &[&str]) -> Request {
    Request::SRem { key: key.to_string(), members: strings(members) }
}

fn hset(key: &str, field: &str, value: &str) -> Request {
    Request::HSet { key: key.to_string(), field: field.to_string(), value: value.to_string() }
}

fn hdel(key: &str, fields: &[&str]) -> Request {
    Request::HDel { key: key.to_string(), fields: strings(fields) }
}

fn smembers(key: &str) -> Request {
    Request::SMembers { key: key.to_string() }
}

fn hgetall(key: &str) -> Request {
    Request::HGetAll { key: key.to_string() }
}

fn scard(key: &str) -> Request {
    Request::SCard { key: key.to_string() }
}

fn del(key: &str) -> Request {
    Request::Del { keys: vec![key.to_string()] }
}

/// The strings of an array reply.
fn items(reply: &Response) -> Vec<String> {
    match reply {
        Response::Array(items) => items
            .iter()
            .map(|item| match item {
                Response::String(Some(text)) => text.clone(),
                other => panic!("expected a string, got {:?}", other),
            })
            .collect(),
        other => panic!("expected an array, got {:?}", other),
    }
}

/// A reply with the order of an unordered reply taken out: set members
/// sorted, hash fields sorted with their values.
fn normalized(request: &Request, reply: Response) -> Response {
    match request {
        Request::SMembers { .. } if matches!(reply, Response::Array(_)) => {
            let mut members = items(&reply);
            members.sort();
            Response::Array(members.into_iter().map(|member| Response::String(Some(member))).collect())
        }
        Request::HGetAll { .. } if matches!(reply, Response::Array(_)) => {
            let flat = items(&reply);
            assert!(flat.len().is_multiple_of(2), "HGETALL replied with an odd number of strings");
            let mut pairs: Vec<&[String]> = flat.chunks(2).collect();
            pairs.sort();
            Response::Array(pairs.concat().into_iter().map(|item| Response::String(Some(item))).collect())
        }
        _ => reply,
    }
}

// ---------------------------------------------------------------------------
// Golden bytes (specification sections 5, 9, 10 and 23)
// ---------------------------------------------------------------------------

#[test]
fn reserved_keys_have_the_golden_bytes() {
    // 23.9.
    assert_eq!(keys::NEXT_CID_KEY, hex("00 64 69 73 6b 64 62 00 6e 65 78 74 5f 63 69 64"));
    assert_eq!(encode_next_cid(1025).to_vec(), hex("00 00 00 00 00 00 04 01"));
    assert_eq!(decode_next_cid(&hex("00 00 00 00 00 00 04 01")), Some(1025));
    assert_eq!(keys::graveyard_key(7).to_vec(), hex("00 03 00 00 00 00 00 00 00 07"));
    assert_eq!((FIRST_CID, CID_BLOCK), (1, 1024));

    // 23.4: the records of the list `big`, collection 7.
    assert_eq!(keys::directory_key(b"big"), hex("00 02 62 69 67"));
    let position = |n: u64| ((1u64 << 63) + n).to_be_bytes();
    assert_eq!(
        keys::element_key(7, keys::PART_MAIN, &position(0)),
        hex("00 01  00 00 00 00 00 00 00 07  00  80 00 00 00 00 00 00 00")
    );
    assert_eq!(
        keys::element_key(7, keys::PART_MAIN, &position(2)),
        hex("00 01  00 00 00 00 00 00 00 07  00  80 00 00 00 00 00 00 02")
    );
    assert_eq!(
        keys::element_key(7, keys::PART_MAIN, &((1u64 << 63) - 1).to_be_bytes()),
        hex("00 01  00 00 00 00 00 00 00 07  00  7f ff ff ff ff ff ff ff")
    );
    // The range `DEL big` removes.
    let (from, to) = keys::collection_range(7);
    assert_eq!(from.to_vec(), hex("00 01 00 00 00 00 00 00 00 07"));
    assert_eq!(to.to_vec(), hex("00 01 00 00 00 00 00 00 00 08"));
    // A carry into the next byte of the collection ID.
    assert_eq!(keys::collection_range(0x01ff).1.to_vec(), hex("00 01 00 00 00 00 00 00 02 00"));
    // The largest collection ID that can be allocated.
    assert_eq!(keys::collection_range(u64::MAX - 1).1.to_vec(), hex("00 01 ff ff ff ff ff ff ff ff"));

    // 23.5 and 23.6: members and fields.
    assert_eq!(keys::element_key(8, keys::PART_MAIN, b"a"), hex("00 01  00 00 00 00 00 00 00 08  00  61"));
    assert_eq!(keys::element_key(9, keys::PART_MAIN, b"name"), hex("00 01  00 00 00 00 00 00 00 09  00  6e 61 6d 65"));
    assert_eq!(keys::directory_key(b"user:1"), hex("00 02 75 73 65 72 3a 31"));
    // A member of zero length is the part's prefix and nothing more.
    assert_eq!(keys::element_key(8, keys::PART_MAIN, b""), hex("00 01  00 00 00 00 00 00 00 08  00"));
    assert_eq!(keys::element_key(8, keys::PART_SCORE_INDEX, b""), hex("00 01  00 00 00 00 00 00 00 08  01"));

    // The range of one part, and of the last part.
    let (from, to) = keys::part_range(8, keys::PART_MAIN);
    assert_eq!((from, to), (hex("00 01 00 00 00 00 00 00 00 08 00"), hex("00 01 00 00 00 00 00 00 00 08 01")));
    let (from, to) = keys::part_range(8, 0xff);
    assert_eq!((from, to), (hex("00 01 00 00 00 00 00 00 00 08 ff"), hex("00 01 00 00 00 00 00 00 00 09")));
}

#[test]
fn keys_are_classified_by_their_first_bytes() {
    assert_eq!(keys::classify(b"tags"), KeyClass::Header);
    assert_eq!(keys::classify(b""), KeyClass::Header);
    assert_eq!(keys::classify(b"\x01"), KeyClass::Header);
    assert_eq!(keys::classify(FORMAT_MARKER_KEY), KeyClass::Marker);
    assert_eq!(keys::classify(keys::NEXT_CID_KEY), KeyClass::NextCid);
    assert_eq!(
        keys::classify(&hex("00 01 00 00 00 00 00 00 00 08 00 61 62")),
        KeyClass::Element { cid: 8, part: 0, suffix: b"ab" }
    );
    assert_eq!(
        keys::classify(&hex("00 01 00 00 00 00 00 00 00 08 01")),
        KeyClass::Element { cid: 8, part: 1, suffix: b"" }
    );
    assert_eq!(keys::classify(&hex("00 02 62 69 67")), KeyClass::Directory { user_key: b"big" });
    assert_eq!(keys::classify(&hex("00 02")), KeyClass::Directory { user_key: b"" });
    assert_eq!(keys::classify(&hex("00 03 00 00 00 00 00 00 00 07")), KeyClass::Graveyard { cid: 7 });
    // Too short for a part, an ID that is never allocated, a graveyard
    // record of the wrong length, and prefixes nothing uses.
    for unknown in [
        "00",
        "00 01",
        "00 01 00 00 00 00 00 00 00 08",
        "00 01 00 00 00 00 00 00 00 00 00 61",
        "00 01 ff ff ff ff ff ff ff ff 00 61",
        "00 03 00 00 00 00 00 00 07",
        "00 03 00 00 00 00 00 00 00 07 00",
        "00 03 00 00 00 00 00 00 00 00",
        "00 04",
        "00 64 69 73 6b 64 62 00",
    ] {
        assert_eq!(keys::classify(&hex(unknown)), KeyClass::Unknown, "{}", unknown);
    }
}

#[test]
fn per_element_headers_have_the_golden_bytes() {
    let cases: [(ValueType, PerElementBody, &str); 6] = [
        // 23.4, before and after `LPUSH big w`.
        (
            ValueType::List,
            PerElementBody::List(ListBody { cid: 7, head: 1 << 63, tail: (1 << 63) + 3 }),
            "22 00  00 00 00 00 00 00 00 07  80 00 00 00 00 00 00 00  80 00 00 00 00 00 00 03",
        ),
        (
            ValueType::List,
            PerElementBody::List(ListBody { cid: 7, head: (1 << 63) - 1, tail: (1 << 63) + 3 }),
            "22 00  00 00 00 00 00 00 00 07  7f ff ff ff ff ff ff ff  80 00 00 00 00 00 00 03",
        ),
        // 23.5 and 23.6.
        (ValueType::Set, PerElementBody::Counted(CountedBody { cid: 8, count: 2 }), "32 00  00 00 00 00 00 00 00 08  02"),
        (ValueType::Hash, PerElementBody::Counted(CountedBody { cid: 9, count: 2 }), "42 00  00 00 00 00 00 00 00 09  02"),
        // The count is a varint: 300 is `ac 02`.
        (ValueType::ZSet, PerElementBody::Counted(CountedBody { cid: 10, count: 300 }), "52 00  00 00 00 00 00 00 00 0a  ac 02"),
        (
            ValueType::Stream,
            PerElementBody::Stream(StreamBody { cid: 11, count: 1, last_ms: 1_700_000_000_000, last_seq: 0 }),
            "72 00  00 00 00 00 00 00 00 0b  01  00 00 01 8b cf e5 68 00  00 00 00 00 00 00 00 00",
        ),
    ];
    for (value_type, body, bytes) in cases {
        let record = per_element_record(value_type, None, &body);
        assert_eq!(record, hex(bytes), "{:?}", body);
        let header = Header::decode(&record).unwrap();
        assert_eq!((header.value_type, header.expiry_ms), (value_type, None));
        assert_eq!(header.per_element().unwrap(), Some(body));
    }

    // With an expiry time the body follows the eight bytes of the time.
    let record = per_element_record(ValueType::Set, Some(1000), &PerElementBody::Counted(CountedBody { cid: 8, count: 2 }));
    assert_eq!(record, hex("32 01  00 00 00 00 00 00 03 e8  00 00 00 00 00 00 00 08  02"));
    let header = Header::decode(&record).unwrap();
    assert_eq!(header.expiry_ms, Some(1000));
    assert_eq!(header.per_element().unwrap(), Some(PerElementBody::Counted(CountedBody { cid: 8, count: 2 })));

    // An inline header has no per-element body.
    assert_eq!(Header::decode(&hex("31 00 02 01 61 01 62")).unwrap().per_element().unwrap(), None);

    // What is refused: collection IDs 0 and u64::MAX, a count of 0, an
    // empty list, a body that is cut short, and bytes after the body.
    for (value_type, body) in [
        (ValueType::Set, "00 00 00 00 00 00 00 00  02"),
        (ValueType::Set, "ff ff ff ff ff ff ff ff  02"),
        (ValueType::Set, "00 00 00 00 00 00 00 08  00"),
        (ValueType::Set, "00 00 00 00 00 00 00 08"),
        (ValueType::Set, "00 00 00 00 00 00 08"),
        (ValueType::Hash, "00 00 00 00 00 00 00 08  02 00"),
        (ValueType::Hash, "00 00 00 00 00 00 00 08  80"),
        (ValueType::ZSet, "00 00 00 00 00 00 00 08  00"),
        (ValueType::List, "00 00 00 00 00 00 00 07  80 00 00 00 00 00 00 00  80 00 00 00 00 00 00 00"),
        (ValueType::List, "00 00 00 00 00 00 00 07  80 00 00 00 00 00 00 01  80 00 00 00 00 00 00 00"),
        (ValueType::List, "00 00 00 00 00 00 00 07  80 00 00 00 00 00 00 00"),
        (ValueType::Stream, "00 00 00 00 00 00 00 0b  00  00 00 01 8b cf e5 68 00  00 00 00 00 00 00 00 00"),
        (ValueType::Stream, "00 00 00 00 00 00 00 0b  01  00 00 01 8b cf e5 68 00"),
        (ValueType::String, "00 00 00 00 00 00 00 08  02"),
        (ValueType::Json, "00 00 00 00 00 00 00 08  02"),
    ] {
        assert!(PerElementBody::decode(value_type, &hex(body)).is_err(), "{:?} {}", value_type, body);
    }
}

fn marker_record() -> (Vec<u8>, Vec<u8>) {
    (hex("00 64 69 73 6b 64 62 00 66 6f 72 6d 61 74"), hex("44 4b 44 42  02 00 00 00  02 00 00 00"))
}

/// A new database whose first collection ID will be `first_cid`, with
/// thresholds that keep one entry inline.
fn db_starting_at(first_cid: u64) -> Db {
    let mut db = Db::new(1, DEFAULT_INLINE_MAX_BYTES);
    db.raw(|raw| raw.put(keys::NEXT_CID_KEY, encode_next_cid(first_cid)).unwrap());
    db
}

#[tokio::test]
async fn a_per_element_set_has_the_golden_bytes() {
    // 23.5, inline.
    let mut db = Db::with_defaults();
    assert_eq!(db.cmd("SADD tags b a").await, Response::Integer(2));
    assert_eq!(db.dump(), vec![marker_record(), (b"tags".to_vec(), hex("31 00 02 01 61 01 62"))]);

    // 23.5, per element, collection 8. The specification's example leaves
    // out the directory record, which every per-element collection has.
    let mut db = db_starting_at(8);
    assert_eq!(db.cmd("SADD tags b a").await, Response::Integer(2));
    let expected = vec![
        (hex("00 01  00 00 00 00 00 00 00 08  00  61"), Vec::new()),
        (hex("00 01  00 00 00 00 00 00 00 08  00  62"), Vec::new()),
        (hex("00 02 74 61 67 73"), hex("00 00 00 00 00 00 00 08")),
        marker_record(),
        // A block of 1024 IDs from 8 on is reserved.
        (keys::NEXT_CID_KEY.to_vec(), hex("00 00 00 00 00 00 04 08")),
        (b"tags".to_vec(), hex("32 00  00 00 00 00 00 00 00 08  02")),
    ];
    assert_eq!(db.dump(), expected);
    assert_eq!(items(&db.cmd("SMEMBERS tags").await), ["a", "b"]);

    // One more member: one element record and the header.
    assert_eq!(db.cmd("SADD tags c a").await, Response::Integer(1));
    let records = db.dump();
    assert_eq!(records.len(), 7);
    assert_eq!(records[2], (hex("00 01  00 00 00 00 00 00 00 08  00  63"), Vec::new()));
    assert_eq!(records[6], (b"tags".to_vec(), hex("32 00  00 00 00 00 00 00 00 08  03")));

    // DEL leaves nothing of it.
    assert_eq!(db.cmd("DEL tags").await, Response::Integer(1));
    assert_eq!(db.dump(), vec![marker_record(), (keys::NEXT_CID_KEY.to_vec(), hex("00 00 00 00 00 00 04 08"))]);
}

#[tokio::test]
async fn a_per_element_hash_has_the_golden_bytes() {
    // 23.6, inline.
    let mut db = Db::with_defaults();
    assert_eq!(db.cmd("HSET user:1 name John").await, Response::Integer(1));
    assert_eq!(db.cmd("HSET user:1 age 30").await, Response::Integer(1));
    assert_eq!(
        db.dump(),
        vec![marker_record(), (b"user:1".to_vec(), hex("41 00 02  03 61 67 65  02 33 30  04 6e 61 6d 65  04 4a 6f 68 6e"))]
    );

    // 23.6, per element, collection 9.
    let mut db = db_starting_at(9);
    assert_eq!(db.cmd("HSET user:1 name John").await, Response::Integer(1));
    assert!(!db.is_per_element("user:1"));
    assert_eq!(db.cmd("HSET user:1 age 30").await, Response::Integer(1));
    let expected = vec![
        (hex("00 01  00 00 00 00 00 00 00 09  00  61 67 65"), hex("33 30")),
        (hex("00 01  00 00 00 00 00 00 00 09  00  6e 61 6d 65"), hex("4a 6f 68 6e")),
        (hex("00 02 75 73 65 72 3a 31"), hex("00 00 00 00 00 00 00 09")),
        marker_record(),
        (keys::NEXT_CID_KEY.to_vec(), hex("00 00 00 00 00 00 04 09")),
        (b"user:1".to_vec(), hex("42 00  00 00 00 00 00 00 00 09  02")),
    ];
    assert_eq!(db.dump(), expected);

    // A new value for a field: its record changes, the header does not.
    assert_eq!(db.cmd("HSET user:1 age 31").await, Response::Integer(0));
    let mut changed = expected.clone();
    changed[0].1 = hex("33 31");
    assert_eq!(db.dump(), changed);
}

// ---------------------------------------------------------------------------
// Commands in both encodings
// ---------------------------------------------------------------------------

/// Members, fields and values that are awkward on purpose.
const ODD: [&str; 12] =
    ["", " ", "a b", "line\r\nbreak", "nul\0mid", "\0lead", "trail\0", "é", "日本語", "\u{1}", "\u{7f}\u{80}", "\u{10ffff}"];

fn set_and_hash_script() -> Vec<Request> {
    let key = |name: &str| name.to_string();
    let mut script = vec![
        // Absent keys.
        smembers("s"),
        scard("s"),
        Request::SIsMember { key: key("s"), member: key("a") },
        srem("s", &["a"]),
        hgetall("h"),
        Request::HGet { key: key("h"), field: key("f") },
        Request::HExists { key: key("h"), field: key("f") },
        hdel("h", &["f"]),
        // Growth, with repeats inside one command and across commands.
        sadd("s", &["a"]),
        sadd("s", &["b", "a", "b", "c"]),
        sadd("s", &ODD),
        sadd("s", &ODD),
        smembers("s"),
        scard("s"),
        hset("h", "f1", "v1"),
        hset("h", "f1", "v1b"),
        hset("h", "f2", ""),
        hset("h", "", "empty field"),
    ];
    for (index, odd) in ODD.iter().enumerate() {
        script.push(hset("h", odd, ODD[(index + 1) % ODD.len()]));
    }
    let long = "x".repeat(5000);
    script.extend([
        hset("h", "long", &long),
        hset("h", &long, "long field"),
        sadd("s", &[&long]),
        hgetall("h"),
        smembers("s"),
        scard("s"),
    ]);
    for probe in ["a", "", "nul\0mid", "missing", "\u{10ffff}", &long] {
        script.push(Request::SIsMember { key: key("s"), member: key(probe) });
        script.push(Request::HGet { key: key("h"), field: key(probe) });
        script.push(Request::HExists { key: key("h"), field: key(probe) });
    }
    script.extend([
        // Wrong types, both ways.
        sadd("h", &["a"]),
        smembers("h"),
        scard("h"),
        srem("h", &["a"]),
        Request::SIsMember { key: key("h"), member: key("a") },
        hset("s", "f", "v"),
        hgetall("s"),
        Request::HGet { key: key("s"), field: key("f") },
        hdel("s", &["f"]),
        Request::HExists { key: key("s"), field: key("f") },
        Request::Get { key: key("s") },
        Request::LLen { key: key("h") },
        Request::Type { key: key("s") },
        Request::Type { key: key("h") },
        Request::Exists { keys: vec![key("s"), key("h"), key("s"), key("none")] },
        // Removal: nothing, some with repeats, the odd ones, the rest.
        srem("s", &["missing"]),
        srem("s", &["a", "a", "missing", "b"]),
        smembers("s"),
        scard("s"),
        hdel("h", &["missing"]),
        hdel("h", &["f1", "f1", "missing", ""]),
        hgetall("h"),
        srem("s", &ODD),
        smembers("s"),
        hdel("h", &ODD),
        hgetall("h"),
        srem("s", &["c", &long]),
        smembers("s"),
        scard("s"),
        Request::Type { key: key("s") },
        Request::Exists { keys: vec![key("s")] },
        hdel("h", &["f2", "long", &long]),
        hgetall("h"),
        Request::Type { key: key("h") },
        // And again from nothing.
        sadd("s", &["again"]),
        hset("h", "again", "v"),
        smembers("s"),
        hgetall("h"),
        // Overwritten by a string, and a string overwritten in turn.
        sadd("s", &ODD),
        Request::Set { key: key("s"), value: key("now a string") },
        smembers("s"),
        Request::Get { key: key("s") },
        del("s"),
        sadd("s", &["z"]),
        smembers("s"),
        Request::Del { keys: vec![key("s"), key("h"), key("s")] },
        Request::Exists { keys: vec![key("s"), key("h")] },
    ]);
    script
}

#[tokio::test]
async fn every_set_and_hash_command_agrees_with_format_1_in_both_encodings() {
    let script = set_and_hash_script();
    let format1 = Db::format1();
    let mut expected = Vec::new();
    for request in &script {
        expected.push(normalized(request, format1.run(request.clone()).await));
    }
    assert!(expected.iter().any(|reply| *reply == Response::Error(WRONGTYPE.to_string())));

    // Thresholds from "everything is per element" to "nothing is".
    for (entries, bytes) in [(0, 0), (1, 16), (4, 64), (15, 100_000), (DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES), (1 << 20, 1 << 30)] {
        let db = Db::new(entries, bytes);
        let mut converted = false;
        for (index, request) in script.iter().enumerate() {
            let reply = db.run(request.clone()).await;
            // Format 2 replies in sorted order as it is.
            if matches!(request, Request::SMembers { .. } | Request::HGetAll { .. }) {
                assert_eq!(normalized(request, reply.clone()), reply, "thresholds {}/{}: {:?} is not sorted", entries, bytes, request);
            }
            assert_eq!(reply, expected[index], "thresholds {}/{}, step {}: {:?}", entries, bytes, index, request);
            converted |= db.check().per_element_collections > 0;
        }
        assert_eq!(converted, entries < (1 << 20), "thresholds {}/{}", entries, bytes);
        let report = db.check();
        assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));
    }
}

// ---------------------------------------------------------------------------
// Thresholds and conversion (specification section 11)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_collection_is_inline_up_to_the_entry_threshold_and_per_element_above_it() {
    // The defaults: 128 entries. The members are short, so the byte
    // threshold is far away.
    let db = Db::with_defaults();
    for n in 0..128 {
        db.run(sadd("s", &[&format!("m{:03}", n)])).await;
        db.run(hset("h", &format!("f{:03}", n), "v")).await;
    }
    assert!(!db.is_per_element("s") && !db.is_per_element("h"));
    // Changing a collection that is exactly at the threshold keeps it inline.
    assert_eq!(db.run(sadd("s", &["m000"])).await, Response::Integer(0));
    assert_eq!(db.run(hset("h", "f000", "w")).await, Response::Integer(0));
    assert!(!db.is_per_element("s") && !db.is_per_element("h"));
    assert_eq!(db.run(sadd("s", &["m128"])).await, Response::Integer(1));
    assert_eq!(db.run(hset("h", "f128", "v")).await, Response::Integer(1));
    assert_eq!(db.collection("s"), Some(PerElementBody::Counted(CountedBody { cid: 1, count: 129 })));
    assert_eq!(db.collection("h"), Some(PerElementBody::Counted(CountedBody { cid: 2, count: 129 })));
    assert_eq!(db.run(scard("s")).await, Response::Integer(129));
    assert_eq!(items(&db.run(smembers("s")).await).len(), 129);
    assert_eq!(items(&db.run(hgetall("h")).await).len(), 258);
    assert_eq!(db.check().elements, 258);

    // One command that adds many members to nothing converts at once.
    let many: Vec<String> = (0..129).map(|n| format!("m{}", n)).collect();
    assert_eq!(db.run(Request::SAdd { key: "big".to_string(), members: many }).await, Response::Integer(129));
    assert_eq!(db.collection("big"), Some(PerElementBody::Counted(CountedBody { cid: 3, count: 129 })));
}

#[tokio::test]
async fn a_collection_is_inline_up_to_the_byte_threshold_and_per_element_above_it() {
    // The threshold is on the length of the whole header record. A set of
    // one member of n bytes (n < 128) is 2 + 1 + 1 + n bytes; a hash of one
    // one-byte field with a value of n bytes is 2 + 1 + 2 + 1 + n.
    let db = Db::new(1000, 64);
    db.run(sadd("at", &[&"m".repeat(60)])).await;
    db.run(sadd("over", &[&"m".repeat(61)])).await;
    db.run(hset("hat", "f", &"v".repeat(58))).await;
    db.run(hset("hover", "f", &"v".repeat(59))).await;
    assert!(!db.is_per_element("at") && !db.is_per_element("hat"));
    assert!(db.is_per_element("over") && db.is_per_element("hover"));

    // The default: 4096 bytes. Three members of 1362 bytes are
    // 2 + 1 + 3 * (2 + 1362) = 4095 bytes; with a fourth of zero bytes
    // 4096; one more byte is too many.
    let db = Db::with_defaults();
    let member = |tag: &str| format!("{}{}", tag, "x".repeat(1361));
    db.run(sadd("s", &[&member("a"), &member("b"), &member("c"), ""])).await;
    assert!(!db.is_per_element("s"));
    db.run(sadd("s", &["1"])).await;
    assert_eq!(db.collection("s"), Some(PerElementBody::Counted(CountedBody { cid: 1, count: 5 })));

    // A hash crosses it when a value grows, with no new field.
    assert_eq!(db.run(hset("h", "f", "small")).await, Response::Integer(1));
    assert_eq!(db.run(hset("h", "g", "small")).await, Response::Integer(1));
    assert!(!db.is_per_element("h"));
    assert_eq!(db.run(hset("h", "f", &"v".repeat(5000))).await, Response::Integer(0));
    assert_eq!(db.collection("h"), Some(PerElementBody::Counted(CountedBody { cid: 2, count: 2 })));
    assert_eq!(db.run(Request::HGet { key: "h".to_string(), field: "g".to_string() }).await, text("small"));
    assert_eq!(db.run(Request::HGet { key: "h".to_string(), field: "f".to_string() }).await, text(&"v".repeat(5000)));
}

#[tokio::test]
async fn a_per_element_collection_never_goes_back_to_inline() {
    let db = Db::new(4, 4096);
    db.run(sadd("s", &["a", "b", "c", "d", "e"])).await;
    for n in 0..5 {
        db.run(hset("h", &format!("f{}", n), "v")).await;
    }
    let (set_cid, hash_cid) = (db.cid("s"), db.cid("h"));
    assert_eq!((set_cid, hash_cid), (1, 2));

    // Far below the threshold, and still per element with the same ID.
    assert_eq!(db.run(srem("s", &["a", "b", "c", "d"])).await, Response::Integer(4));
    assert_eq!(db.run(hdel("h", &["f0", "f1", "f2", "f3"])).await, Response::Integer(4));
    assert_eq!(db.collection("s"), Some(PerElementBody::Counted(CountedBody { cid: 1, count: 1 })));
    assert_eq!(db.collection("h"), Some(PerElementBody::Counted(CountedBody { cid: 2, count: 1 })));
    assert_eq!(items(&db.run(smembers("s")).await), ["e"]);
    assert_eq!(items(&db.run(hgetall("h")).await), ["f4", "v"]);
    // It grows again in place.
    assert_eq!(db.run(sadd("s", &["f"])).await, Response::Integer(1));
    assert_eq!(db.collection("s"), Some(PerElementBody::Counted(CountedBody { cid: 1, count: 2 })));

    // Emptied: the key is gone, and so is every record of the collection.
    assert_eq!(db.run(srem("s", &["e", "f", "missing"])).await, Response::Integer(2));
    assert_eq!(db.run(hdel("h", &["f4"])).await, Response::Integer(1));
    assert_eq!(db.cmd("EXISTS s h").await, Response::Integer(0));
    assert_eq!(db.cmd("TYPE s").await, text("none"));
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));

    // The next collection under the key starts inline, and when it grows
    // it gets an ID that was never used.
    db.run(sadd("s", &["a"])).await;
    db.run(hset("h", "f", "v")).await;
    assert!(!db.is_per_element("s") && !db.is_per_element("h"));
    db.run(sadd("s", &["b", "c", "d", "e"])).await;
    assert_eq!(db.cid("s"), 3);
    let counters = db.storage().format2_counters().unwrap();
    assert_eq!((counters.conversions, counters.emptied, counters.teardowns), (3, 2, 0));
}

#[tokio::test]
async fn either_encoding_is_read_and_written_whatever_the_thresholds_are_now() {
    let mut db = Db::new(2, 4096);
    db.run(sadd("small", &["a", "b", "c"])).await;
    db.run(hset("hsmall", "f1", "v1")).await;
    db.run(hset("hsmall", "f2", "v2")).await;
    db.run(hset("hsmall", "f3", "v3")).await;
    assert!(db.is_per_element("small") && db.is_per_element("hsmall"));

    // Per-element collections of three entries under the default thresholds.
    db.reopen_with_thresholds(DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES);
    assert_eq!(items(&db.run(smembers("small")).await), ["a", "b", "c"]);
    assert_eq!(items(&db.run(hgetall("hsmall")).await), ["f1", "v1", "f2", "v2", "f3", "v3"]);
    assert_eq!(db.run(sadd("small", &["d"])).await, Response::Integer(1));
    assert_eq!(db.run(srem("small", &["a"])).await, Response::Integer(1));
    assert_eq!(db.run(hset("hsmall", "f4", "v4")).await, Response::Integer(1));
    assert_eq!(db.run(hdel("hsmall", &["f1"])).await, Response::Integer(1));
    assert!(db.is_per_element("small") && db.is_per_element("hsmall"));
    assert_eq!(items(&db.run(smembers("small")).await), ["b", "c", "d"]);

    // Inline collections of a hundred entries under thresholds of two.
    let members: Vec<String> = (0..100).map(|n| format!("m{:02}", n)).collect();
    db.run(Request::SAdd { key: "large".to_string(), members: members.clone() }).await;
    for n in 0..100 {
        db.run(hset("hlarge", &format!("f{:02}", n), "v")).await;
    }
    assert!(!db.is_per_element("large") && !db.is_per_element("hlarge"));
    db.reopen_with_thresholds(2, 4096);
    assert_eq!(items(&db.run(smembers("large")).await), members);
    assert_eq!(db.run(scard("large")).await, Response::Integer(100));
    assert_eq!(db.cmd("SISMEMBER large m50").await, Response::Integer(1));
    assert_eq!(db.cmd("HGET hlarge f50").await, text("v"));
    assert!(!db.is_per_element("large") && !db.is_per_element("hlarge"), "a read converts nothing");
    // A write that does not change it leaves it as it is; one that does
    // stores it as the thresholds now say.
    assert_eq!(db.run(sadd("large", &["m00"])).await, Response::Integer(0));
    assert_eq!(db.run(srem("large", &["missing"])).await, Response::Integer(0));
    assert!(!db.is_per_element("large"));
    assert_eq!(db.run(srem("large", &["m00"])).await, Response::Integer(1));
    assert_eq!(db.run(hdel("hlarge", &["f00"])).await, Response::Integer(1));
    assert_eq!(db.collection("large").map(|body| body.cid()).is_some(), db.is_per_element("large"));
    assert_eq!(items(&db.run(smembers("large")).await), members[1..]);
    assert_eq!(items(&db.run(hgetall("hlarge")).await).len(), 198);
    db.check();
}

// ---------------------------------------------------------------------------
// Removing a whole collection (specification section 12)
// ---------------------------------------------------------------------------

/// A database with thresholds of two entries, holding the per-element set
/// `s` (collection 1) and the per-element hash `h` (collection 2).
async fn db_with_two_collections() -> Db {
    let db = Db::new(2, 4096);
    db.run(sadd("s", &["a", "b", "c"])).await;
    for n in 0..3 {
        db.run(hset("h", &format!("f{}", n), "v")).await;
    }
    assert_eq!((db.cid("s"), db.cid("h")), (1, 2));
    db
}

/// Nothing is left of collections 1 and 2: no element and no directory record.
fn assert_torn_down(db: &Db, teardowns: u64) {
    let report = db.check();
    assert_eq!((report.elements, report.directory_records, report.per_element_collections), (0, 0, 0));
    assert_eq!(db.storage().format2_counters().unwrap().teardowns, teardowns);
}

#[tokio::test]
async fn del_removes_every_record_of_a_per_element_collection() {
    let db = db_with_two_collections().await;
    assert_eq!(db.cmd("DEL s h s missing").await, Response::Integer(2));
    assert_torn_down(&db, 2);
    assert_eq!(db.check().headers, 0);
    assert_eq!(db.run(smembers("s")).await, Response::Array(Vec::new()));
}

#[tokio::test]
async fn set_over_a_per_element_collection_removes_its_records() {
    let db = db_with_two_collections().await;
    assert_eq!(db.cmd("SET s text").await, Response::Ok);
    assert_eq!(db.cmd("SET h text").await, Response::Ok);
    assert_torn_down(&db, 2);
    assert_eq!(db.cmd("GET s").await, text("text"));
    assert_eq!(db.run(smembers("s")).await, Response::Error(WRONGTYPE.to_string()));
    assert_eq!(db.check().headers, 2);
}

#[tokio::test]
async fn the_storage_methods_read_write_and_remove_per_element_collections() {
    let db = db_with_two_collections().await;
    let storage: Arc<dyn Storage> = db.storage().clone();

    // Read whole.
    let expected_set: HashSet<String> = strings(&["a", "b", "c"]).into_iter().collect();
    assert_eq!(storage.get("s").await.unwrap(), Some(DataType::Set(expected_set)));
    let expected_hash: HashMap<String, String> = (0..3).map(|n| (format!("f{}", n), "v".to_string())).collect();
    assert_eq!(storage.get("h").await.unwrap(), Some(DataType::Hash(expected_hash)));
    assert!(storage.exists("s").await.unwrap());
    assert_eq!(storage.get_type("h").await.unwrap(), Some("hash".to_string()));

    // Replaced by a small value of the same type: the old collection goes,
    // the new one is inline.
    storage.set("s", DataType::Set(strings(&["x"]).into_iter().collect())).await.unwrap();
    assert!(!db.is_per_element("s"));
    assert_eq!(items(&db.run(smembers("s")).await), ["x"]);
    assert_eq!(db.storage().format2_counters().unwrap().teardowns, 1);

    // Replaced by a large value of another type: stored per element, with a new ID.
    let large: HashSet<String> = (0..50).map(|n| format!("m{:02}", n)).collect();
    storage.set("h", DataType::Set(large.clone())).await.unwrap();
    assert_eq!(db.collection("h"), Some(PerElementBody::Counted(CountedBody { cid: 3, count: 50 })));
    assert_eq!(storage.get("h").await.unwrap(), Some(DataType::Set(large)));
    assert_eq!(db.run(scard("h")).await, Response::Integer(50));
    let fields: HashMap<String, String> = (0..50).map(|n| (format!("f{:02}", n), format!("v{}", n))).collect();
    storage.set("h2", DataType::Hash(fields.clone())).await.unwrap();
    assert_eq!(db.collection("h2"), Some(PerElementBody::Counted(CountedBody { cid: 4, count: 50 })));
    assert_eq!(storage.get("h2").await.unwrap(), Some(DataType::Hash(fields)));
    assert_eq!(db.cmd("HGET h2 f07").await, text("v7"));

    // Deleted.
    assert!(storage.delete("h").await.unwrap());
    assert!(storage.delete("h2").await.unwrap());
    assert!(storage.delete("s").await.unwrap());
    assert!(!storage.delete("s").await.unwrap());
    assert_torn_down(&db, 4);
    assert_eq!(db.check().headers, 0);
}

#[tokio::test]
async fn an_expired_per_element_collection_is_absent_and_the_next_write_removes_it() {
    // No command sets an expiry time yet: put one into the headers.
    let mut db = db_with_two_collections().await;
    db.raw(|raw| {
        for (key, value_type, cid) in [("s", ValueType::Set, 1), ("h", ValueType::Hash, 2)] {
            let body = PerElementBody::Counted(CountedBody { cid, count: 3 });
            raw.put(key, per_element_record(value_type, Some(1000), &body)).unwrap();
        }
    });
    db.clock.set(999);
    assert_eq!(items(&db.run(smembers("s")).await), ["a", "b", "c"]);
    assert_eq!(db.run(scard("s")).await, Response::Integer(3));
    assert_eq!(db.cmd("HGET h f1").await, text("v"));
    // A write to a live collection keeps the expiry time.
    assert_eq!(db.run(sadd("s", &["d"])).await, Response::Integer(1));
    assert_eq!(db.run(srem("s", &["d"])).await, Response::Integer(1));
    db.check();

    db.clock.set(1000);
    for request in [smembers("s"), hgetall("h")] {
        assert_eq!(db.run(request).await, Response::Array(Vec::new()));
    }
    assert_eq!(db.run(scard("s")).await, Response::Integer(0));
    assert_eq!(db.cmd("SISMEMBER s a").await, Response::Integer(0));
    assert_eq!(db.cmd("HEXISTS h f1").await, Response::Integer(0));
    assert_eq!(db.cmd("EXISTS s h").await, Response::Integer(0));
    assert_eq!(db.cmd("TYPE s").await, text("none"));
    // Reads remove nothing.
    assert_eq!(db.check().elements, 6);

    // A write starts from nothing, and removes what was there in the same
    // batch: here a set where the hash was, and a removal that finds nothing.
    assert_eq!(db.run(sadd("h", &["new"])).await, Response::Integer(1));
    assert_eq!(db.run(srem("s", &["a"])).await, Response::Integer(0));
    assert_torn_down(&db, 2);
    assert_eq!(items(&db.run(smembers("h")).await), ["new"]);
    assert_eq!(db.cmd("EXISTS s").await, Response::Integer(0));
    assert_eq!(db.check().headers, 1);

    // The new set has no expiry time.
    db.clock.set(u64::MAX);
    assert_eq!(items(&db.run(smembers("h")).await), ["new"]);
}

// ---------------------------------------------------------------------------
// Scans inside a collection
// ---------------------------------------------------------------------------

/// Everything a scan returns, forwards.
fn forwards(scan: &mut PartScan<'_>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut found = Vec::new();
    scan.first();
    while let Some((suffix, value)) = scan.current().unwrap() {
        found.push((suffix.to_vec(), value.to_vec()));
        scan.next();
    }
    found
}

/// Everything a scan returns, backwards.
fn backwards(scan: &mut PartScan<'_>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut found = Vec::new();
    scan.last();
    while let Some((suffix, value)) = scan.current().unwrap() {
        found.push((suffix.to_vec(), value.to_vec()));
        scan.prev();
    }
    found
}

#[test]
fn a_scan_never_leaves_its_part() {
    let dir = TempDir::new().unwrap();
    let db = raw_open(dir.path());
    // Suffixes that sort first and last, and ones that look like the
    // neighbouring keys.
    let suffixes: [&[u8]; 7] = [b"", b"\x00", b"\x00\x00", b"a", b"b", b"\xff", b"\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff"];
    // Collections next to each other, with a carry between 0xff and 0x100,
    // and the largest ID there is.
    let cids = [1u64, 6, 7, 8, 0xff, 0x100, 0x0700_0000_0000_0000, u64::MAX - 2, u64::MAX - 1];
    let parts = [0u8, 1, 2, 0xfe, 0xff];
    let value_of = |cid: u64, part: u8, suffix: &[u8]| format!("{}/{}/{:02x?}", cid, part, suffix).into_bytes();
    for cid in cids {
        for part in parts {
            // Collection 8 has nothing in part 1, and collection 6 nothing at all.
            if (cid == 8 && part == 1) || cid == 6 {
                continue;
            }
            for suffix in suffixes {
                db.put(keys::element_key(cid, part, suffix), value_of(cid, part, suffix)).unwrap();
            }
        }
    }
    // Everything else a database holds: user keys that sort first and last,
    // directory records, and the other reserved records.
    for key in [&b""[..], b"\x01", b"\x01\x00", b"a", b"\xff\xff"] {
        db.put(key, b"user").unwrap();
        db.put(keys::directory_key(key), 7u64.to_be_bytes()).unwrap();
    }
    db.put(FORMAT_MARKER_KEY, b"marker").unwrap();
    db.put(keys::NEXT_CID_KEY, encode_next_cid(9)).unwrap();
    db.put(keys::graveyard_key(7), b"").unwrap();
    db.put(hex("00 00"), b"reserved").unwrap();
    db.put(hex("00 01"), b"reserved").unwrap();
    db.put(hex("00 01 00 00 00 00 00 00 00 07"), b"too short to be an element").unwrap();
    // Half of it in a file, half in the memtable.
    db.flush().unwrap();
    for cid in [7u64, 8] {
        db.put(keys::element_key(cid, 0, b"late"), value_of(cid, 0, b"late")).unwrap();
    }

    for cid in cids {
        for part in parts {
            let mut expected: Vec<(Vec<u8>, Vec<u8>)> = if (cid == 8 && part == 1) || cid == 6 {
                Vec::new()
            } else {
                suffixes.iter().map(|suffix| (suffix.to_vec(), value_of(cid, part, suffix))).collect()
            };
            if (cid == 7 || cid == 8) && part == 0 {
                expected.push((b"late".to_vec(), value_of(cid, 0, b"late")));
                expected.sort();
            }
            let mut scan = PartScan::new(&db, cid, part);
            assert_eq!(scan.current().unwrap(), None, "a new scan is on nothing");
            assert_eq!(forwards(&mut scan), expected, "collection {} part {}", cid, part);
            let mut reversed = expected.clone();
            reversed.reverse();
            assert_eq!(backwards(&mut scan), reversed, "collection {} part {} backwards", cid, part);

            // Seeks land inside the part or nowhere.
            let pick = |found: Option<(&[u8], &[u8])>| found.map(|(suffix, _)| suffix.to_vec());
            for probe in [&b""[..], b"\x00", b"\x00\x01", b"aa", b"c", b"\xff", b"\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff"] {
                scan.seek(probe);
                let at_or_after = expected.iter().map(|(suffix, _)| suffix.clone()).find(|suffix| suffix.as_slice() >= probe);
                assert_eq!(pick(scan.current().unwrap()), at_or_after, "seek {:02x?} in {}/{}", probe, cid, part);
                scan.seek_for_prev(probe);
                let at_or_before = expected.iter().map(|(suffix, _)| suffix.clone()).rfind(|suffix| suffix.as_slice() <= probe);
                assert_eq!(pick(scan.current().unwrap()), at_or_before, "seek_for_prev {:02x?} in {}/{}", probe, cid, part);
            }
            // Walking off either end stays off it.
            scan.first();
            scan.prev();
            assert_eq!(scan.current().unwrap(), None);
            scan.last();
            scan.next();
            assert_eq!(scan.current().unwrap(), None);
        }
    }

    // A scan in a snapshot sees the records of the moment of the snapshot.
    let snapshot = db.snapshot();
    db.put(keys::element_key(7, 0, b"after the snapshot"), b"").unwrap();
    db.delete(keys::element_key(7, 0, b"a")).unwrap();
    let mut batch = rocksdb::WriteBatch::default();
    batch.delete_range(keys::collection_range(8).0, keys::collection_range(8).1);
    db.write(batch).unwrap();
    let mut in_snapshot = PartScan::in_snapshot(&snapshot, 7, 0);
    assert_eq!(forwards(&mut in_snapshot).len(), 8);
    assert_eq!(forwards(&mut PartScan::in_snapshot(&snapshot, 8, 0)).len(), 8);
    let mut latest = PartScan::new(&db, 7, 0);
    let now: Vec<Vec<u8>> = forwards(&mut latest).into_iter().map(|(suffix, _)| suffix).collect();
    assert_eq!(now.len(), 8);
    assert!(now.contains(&b"after the snapshot".to_vec()) && !now.contains(&b"a".to_vec()));
    // The range delete took collection 8 and nothing of 7 or 0xff.
    assert_eq!(forwards(&mut PartScan::new(&db, 8, 0)), Vec::new());
    assert_eq!(backwards(&mut PartScan::new(&db, 8, 0xff)), Vec::new());
    assert_eq!(forwards(&mut PartScan::new(&db, 7, 0xff)).len(), 7);
    assert_eq!(forwards(&mut PartScan::new(&db, 0xff, 0)).len(), 7);
}

#[tokio::test]
async fn reads_of_one_collection_see_nothing_of_its_neighbours() {
    // Collections 1 to 6, alternately sets and hashes, under user keys that
    // sort around the reserved prefix; members that look like key bytes.
    let db = Db::new(0, 0);
    let names = ["", "\u{1}", "\u{1}\u{0}", "a", "\u{7f}", "\u{10ffff}"];
    let odd = ["", "\0", "\0\0", "\u{1}", "a", "\u{10ffff}"];
    for (index, name) in names.iter().enumerate() {
        for (n, member) in odd.iter().enumerate().take(index + 1) {
            if index % 2 == 0 {
                assert_eq!(db.run(sadd(name, &[member])).await, Response::Integer(1));
            } else {
                assert_eq!(db.run(hset(name, member, &format!("{}-{}", index, n))).await, Response::Integer(1));
            }
        }
    }
    for (index, name) in names.iter().enumerate() {
        assert_eq!(db.cid(name), index as u64 + 1);
        let mut expected: Vec<&str> = odd[..index + 1].to_vec();
        expected.sort();
        if index % 2 == 0 {
            assert_eq!(items(&db.run(smembers(name)).await), expected, "set {:?}", name);
            assert_eq!(db.run(scard(name)).await, Response::Integer(index as i64 + 1));
            for (n, member) in odd.iter().enumerate() {
                let reply = db.run(Request::SIsMember { key: name.to_string(), member: member.to_string() }).await;
                assert_eq!(reply, Response::Integer((n <= index) as i64), "{:?} in {:?}", member, name);
            }
        } else {
            let fields: Vec<String> = items(&db.run(hgetall(name)).await).chunks(2).map(|pair| pair[0].clone()).collect();
            assert_eq!(fields, expected, "hash {:?}", name);
            for (n, field) in odd.iter().enumerate() {
                let reply = db.run(Request::HGet { key: name.to_string(), field: field.to_string() }).await;
                let expected = if n <= index { text(&format!("{}-{}", index, n)) } else { Response::Null };
                assert_eq!(reply, expected, "{:?} in {:?}", field, name);
            }
        }
    }
    // Removing one in the middle leaves its neighbours whole.
    assert_eq!(db.run(del("a")).await, Response::Integer(1));
    assert_eq!(items(&db.run(smembers("\u{1}\u{0}")).await).len(), 3);
    assert_eq!(items(&db.run(smembers("\u{7f}")).await).len(), 5);
    assert_eq!(db.check().elements, 1 + 2 + 3 + 5 + 6);
}

#[tokio::test]
async fn counts_come_from_the_header_and_a_wrong_one_is_reported() {
    let mut db = db_with_two_collections().await;
    db.raw(|raw| {
        let wrong = PerElementBody::Counted(CountedBody { cid: 1, count: 1_000_000_000_000 });
        raw.put("s", per_element_record(ValueType::Set, None, &wrong)).unwrap();
    });
    // SCARD reads the header and no element: it repeats the wrong number,
    // at once, where a scan would have counted three.
    assert_eq!(db.run(scard("s")).await, Response::Integer(1_000_000_000_000));
    assert_eq!(items(&db.run(smembers("s")).await), ["a", "b", "c"]);
    let report = db.storage().check().unwrap().unwrap();
    assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
    assert!(report.problems[0].contains("the header counts 1000000000000 members but 3 member records exist"), "{:?}", report.problems);
}

// ---------------------------------------------------------------------------
// Collection IDs (specification section 10)
// ---------------------------------------------------------------------------

#[test]
fn the_allocator_reserves_a_block_before_it_hands_out_an_id() {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(raw_open(dir.path()));
    let stored = |db: &rocksdb::DB| db.get(keys::NEXT_CID_KEY).unwrap().map(|bytes| decode_next_cid(&bytes).unwrap());

    let allocator = CidAllocator::open(db.clone()).unwrap();
    assert_eq!(stored(&db), None, "opening writes nothing");
    assert_eq!(allocator.reserved_below(), 1);
    assert_eq!(allocator.allocate().unwrap(), 1);
    assert_eq!(stored(&db), Some(1025));
    assert_eq!(allocator.reserved_below(), 1025);
    for expected in 2..=1024 {
        assert_eq!(allocator.allocate().unwrap(), expected);
    }
    assert_eq!(stored(&db), Some(1025), "a block lasts 1024 IDs");
    assert_eq!(allocator.allocate().unwrap(), 1025);
    assert_eq!(stored(&db), Some(2049));
    assert_eq!(allocator.allocate().unwrap(), 1026);
    drop(allocator);

    // After a restart, clean or not, the rest of the block is skipped.
    let allocator = CidAllocator::open(db.clone()).unwrap();
    assert_eq!(stored(&db), Some(2049));
    assert_eq!(allocator.allocate().unwrap(), 2049);
    assert_eq!(stored(&db), Some(3073));
    drop(allocator);

    // Near the end of the ID space: u64::MAX is never handed out, and
    // running out is an error, not a wrap-around.
    db.put(keys::NEXT_CID_KEY, encode_next_cid(u64::MAX - 1500)).unwrap();
    let allocator = CidAllocator::open(db.clone()).unwrap();
    assert_eq!(allocator.allocate().unwrap(), u64::MAX - 1500);
    for _ in 1..1024 {
        allocator.allocate().unwrap();
    }
    assert_eq!(stored(&db), Some(u64::MAX - 476));
    let error = allocator.allocate().unwrap_err().to_string();
    assert!(error.contains("Collection ID space exhausted"), "{}", error);
    assert_eq!(stored(&db), Some(u64::MAX - 476), "a failed reservation writes nothing");
    assert!(allocator.allocate().is_err());
    drop(allocator);

    // A record that is not eight bytes holding a usable number refuses to open.
    for bad in [&b""[..], b"\x00\x00\x00\x01", &[0u8; 8], &[0u8; 9]] {
        db.put(keys::NEXT_CID_KEY, bad).unwrap();
        let error = CidAllocator::open(db.clone()).err().expect("a corrupt record was accepted").to_string();
        assert!(error.contains("Corrupt collection ID record"), "{}", error);
    }
    assert_eq!(decode_next_cid(&[0u8; 8]), None);
    assert_eq!(decode_next_cid(&u64::MAX.to_be_bytes()), Some(u64::MAX));
}

/// Copy a database directory as it is on disk right now. Opening the copy
/// is opening the database after the process was killed at this moment:
/// whatever the process wrote is there, and nothing it would have done on a
/// clean close.
fn crash_image(from: &Path, to: &Path) {
    let names = |dir: &Path| -> BTreeSet<std::ffi::OsString> {
        std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name()).filter(|name| name != "LOCK").collect()
    };
    // RocksDB removes files it no longer needs in the background. A copy is
    // an image of one moment only if the set of files did not change while
    // it was made, so copy again until that is so.
    for _ in 0..50 {
        let _ = std::fs::remove_dir_all(to);
        std::fs::create_dir_all(to).unwrap();
        let before = names(from);
        let copied = before.iter().all(|name| std::fs::copy(from.join(name), to.join(name)).is_ok());
        if copied && names(from) == before {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("the files of {} never stopped changing", from.display());
}

#[tokio::test]
async fn collection_ids_are_never_reused_across_reopens_and_crashes() {
    let mut db = Db::new(1, 4096);
    assert_eq!(db.storage().check().unwrap().unwrap().next_cid, None, "no record before the first conversion");
    db.run(sadd("inline", &["a"])).await;
    assert_eq!(db.check().next_cid, None);
    db.run(sadd("a", &["1", "2"])).await;
    db.run(sadd("b", &["1", "2"])).await;
    assert_eq!((db.cid("a"), db.cid("b")), (1, 2));
    assert_eq!(db.check().next_cid, Some(1025));
    // A deleted collection's ID does not come back.
    db.run(del("b")).await;
    db.run(sadd("b", &["1", "2"])).await;
    assert_eq!(db.cid("b"), 3);

    // A clean reopen skips the rest of the block.
    db.reopen();
    assert_eq!(db.check().next_cid, Some(1025), "opening reserves nothing");
    db.run(sadd("c", &["1", "2"])).await;
    assert_eq!(db.cid("c"), 1025);
    assert_eq!(db.check().next_cid, Some(2049));

    // The process dies: with collections converted, deleted and emptied
    // since the last reservation, and nothing flushed or closed.
    db.run(sadd("d", &["1", "2"])).await;
    db.run(del("c")).await;
    db.run(srem("d", &["1", "2"])).await;
    db.run(sadd("e", &["1", "2"])).await;
    assert_eq!(db.cid("e"), 1027);
    let image = TempDir::new().unwrap();
    let image_path = image.path().join("db");
    crash_image(&db.path, &image_path);
    let mut used: BTreeSet<u64> = [1, 2, 3, 1025, 1026, 1027].into_iter().collect();

    let mut crashed = Db { open: None, clock: Arc::new(ManualClock::new(0)), options: options(2, 1, 4096), path: image_path, _dir: image };
    crashed.reopen();
    let report = crashed.check();
    assert_eq!(report.next_cid, Some(2049));
    let survivors: BTreeMap<Vec<u8>, u64> = report.collections.iter().map(|c| (c.key.clone(), c.body.cid())).collect();
    assert_eq!(survivors, BTreeMap::from([(b"a".to_vec(), 1), (b"b".to_vec(), 3), (b"e".to_vec(), 1027)]));
    for key in ["c", "d", "f", "g"] {
        crashed.run(sadd(key, &["1", "2"])).await;
        let cid = crashed.cid(key);
        assert!(used.insert(cid), "collection ID {} was handed out twice", cid);
        assert!(cid >= 2049, "collection ID {} is inside a block reserved before the crash", cid);
    }
    assert_eq!(crashed.check().next_cid, Some(3073));
}

#[tokio::test]
async fn a_corrupt_or_exhausted_collection_id_record_fails_safely() {
    // Exhausted: the command that needs an ID fails and changes nothing;
    // everything that needs none still works.
    let mut db = Db::new(1, 4096);
    db.run(sadd("s", &["a"])).await;
    db.raw(|raw| raw.put(keys::NEXT_CID_KEY, encode_next_cid(u64::MAX - 3)).unwrap());
    let reply = db.run(sadd("s", &["b"])).await;
    assert!(matches!(&reply, Response::Error(message) if message.contains("Collection ID space exhausted")), "{:?}", reply);
    let reply = db.run(hset("h", "f", "v")).await;
    assert_eq!(reply, Response::Integer(1));
    let reply = db.run(hset("h", "g", "v")).await;
    assert!(matches!(&reply, Response::Error(message) if message.contains("Collection ID space exhausted")), "{:?}", reply);
    assert_eq!(items(&db.run(smembers("s")).await), ["a"]);
    assert_eq!(items(&db.run(hgetall("h")).await), ["f", "v"]);
    assert_eq!(db.cmd("SET k v").await, Response::Ok);
    let report = db.check();
    assert_eq!((report.elements, report.directory_records, report.next_cid), (0, 0, Some(u64::MAX - 3)));

    // Corrupt: the database does not open, rather than risk reusing an ID.
    db.close();
    raw_open(&db.path).put(keys::NEXT_CID_KEY, b"junk").unwrap();
    let error = RocksDBStorage::with_options(&db.path, &db.options).err().expect("the database opened").to_string();
    assert!(error.contains("Corrupt collection ID record"), "{}", error);
}

#[tokio::test]
async fn a_graveyard_record_is_finished_when_the_database_opens() {
    let mut db = db_with_two_collections().await;
    db.raw(|raw| {
        // Collection 40 was being removed when the process stopped: its
        // header and directory record are gone, its elements are not.
        for suffix in [&b""[..], b"a", b"\xff\xff"] {
            raw.put(keys::element_key(40, 0, suffix), b"").unwrap();
            raw.put(keys::element_key(40, 1, suffix), b"x").unwrap();
        }
        raw.put(keys::graveyard_key(40), b"").unwrap();
        // One for a collection with no records left, which is harmless.
        raw.put(keys::graveyard_key(41), b"").unwrap();
        let before = check::verify(raw).unwrap();
        assert_eq!(before.problems.iter().filter(|problem| problem.contains("graveyard record")).count(), 2, "{:?}", before.problems);
        assert!(before.problems.iter().any(|problem| problem.contains("6 orphaned element records of collection 40")), "{:?}", before.problems);
    });
    // Opening removed them and nothing else.
    let report = db.check();
    assert_eq!((report.elements, report.per_element_collections), (6, 2));
    assert_eq!(items(&db.run(smembers("s")).await), ["a", "b", "c"]);
    let records = db.dump();
    assert!(!records.iter().any(|(key, _)| key.starts_with(&keys::GRAVEYARD_PREFIX)), "{:02x?}", records);

    // A record under the graveyard prefix that is not a graveyard record is
    // left alone and reported.
    db.raw(|raw| raw.put(hex("00 03 01"), b"").unwrap());
    let report = db.storage().check().unwrap().unwrap();
    assert_eq!(report.problems, vec!["unknown reserved record [00, 03, 01]".to_string()]);
    assert_eq!(items(&db.run(smembers("s")).await), ["a", "b", "c"]);
}

// ---------------------------------------------------------------------------
// The consistency checker (specification section 19)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_checker_reports_each_kind_of_damage() {
    let mut db = db_with_two_collections().await;
    db.run(sadd("inline", &["a"])).await;
    db.cmd("SET text value").await;
    db.cmd("JSON.SET doc $ {\"a\":1}").await;
    db.close();
    let raw = raw_open(&db.path);
    let original = dump_of(&raw);
    let clean = check::verify(&raw).unwrap();
    assert!(clean.is_clean(), "{:?}", clean.problems);
    assert_eq!(
        (clean.headers, clean.per_element_collections, clean.elements, clean.directory_records, clean.next_cid),
        (5, 2, 6, 2, Some(1025))
    );
    assert_eq!(clean.collections.len(), 2);
    assert_eq!((clean.collections[0].key.as_slice(), clean.collections[0].value_type), (&b"s"[..], ValueType::Set));
    assert_eq!((clean.collections[1].key.as_slice(), clean.collections[1].value_type), (&b"h"[..], ValueType::Hash));

    let counted = |value_type, cid, count| per_element_record(value_type, None, &PerElementBody::Counted(CountedBody { cid, count }));
    type Damage = Box<dyn Fn(&rocksdb::DB)>;
    let put = |key: Vec<u8>, value: Vec<u8>| -> Damage { Box::new(move |raw| raw.put(&key, &value).unwrap()) };
    let delete = |key: Vec<u8>| -> Damage { Box::new(move |raw| raw.delete(&key).unwrap()) };
    let cases: Vec<(&str, Vec<Damage>, &str)> = vec![
        ("an element of no collection", vec![put(keys::element_key(77, 0, b"x"), Vec::new())], "1 orphaned element records of collection 77"),
        ("elements left by a removed collection", vec![delete(b"s".to_vec()), delete(keys::directory_key(b"s"))], "3 orphaned element records of collection 1"),
        ("no directory record", vec![delete(keys::directory_key(b"s"))], "key \"s\": no directory record for its collection 1"),
        ("a directory record without a header", vec![put(keys::directory_key(b"ghost"), 55u64.to_be_bytes().to_vec())], "a directory record names collection 55 for key \"ghost\", which has no per-element header"),
        ("a directory record for an inline key", vec![put(keys::directory_key(b"inline"), 55u64.to_be_bytes().to_vec())], "which has no per-element header"),
        ("a directory record naming another collection", vec![put(keys::directory_key(b"s"), 2u64.to_be_bytes().to_vec())], "the directory record of key \"s\" names collection 2 but its header names 1"),
        ("a directory record that holds no ID", vec![put(keys::directory_key(b"s"), b"xyz".to_vec())], "does not hold a collection ID"),
        ("a count that is too high", vec![put(b"s".to_vec(), counted(ValueType::Set, 1, 4))], "the header counts 4 members but 3 member records exist"),
        ("a count that is too low", vec![put(b"h".to_vec(), counted(ValueType::Hash, 2, 2))], "the header counts 2 fields but 3 field records exist"),
        ("a lost element", vec![delete(keys::element_key(1, 0, b"b"))], "the header counts 3 members but 2 member records exist"),
        ("an extra element", vec![put(keys::element_key(2, 0, b"extra"), b"v".to_vec())], "the header counts 3 fields but 4 field records exist"),
        ("a set member with a value", vec![put(keys::element_key(1, 0, b"a"), b"x".to_vec())], "a set member's value is empty"),
        ("a set record in another part", vec![put(keys::element_key(1, 1, b"a"), Vec::new())], "a record in part 0x01, which a set does not have"),
        ("a hash record in another part", vec![put(keys::element_key(2, 0xff, b""), Vec::new())], "a record in part 0xff, which a hash does not have"),
        ("a high-water mark that is too low", vec![put(keys::NEXT_CID_KEY.to_vec(), encode_next_cid(2).to_vec())], "key \"h\": its collection ID 2 is not below the high-water mark 2"),
        ("no high-water mark", vec![delete(keys::NEXT_CID_KEY.to_vec())], "has collection ID 1 but the database has no high-water mark"),
        ("a high-water mark that does not decode", vec![put(keys::NEXT_CID_KEY.to_vec(), b"abc".to_vec())], "the collection ID high-water mark does not decode"),
        ("two keys with one collection", vec![put(b"twin".to_vec(), counted(ValueType::Set, 1, 3)), put(keys::directory_key(b"twin"), 1u64.to_be_bytes().to_vec())], "share collection ID 1"),
        ("an unknown reserved record", vec![put(hex("00 05 6a 75 6e 6b"), Vec::new())], "unknown reserved record [00, 05, 6a, 75, 6e, 6b]"),
        ("an element key too short for a part", vec![put(hex("00 01 00 00 00 00 00 00 00 01"), Vec::new())], "unknown reserved record"),
        ("a graveyard record", vec![put(keys::graveyard_key(9).to_vec(), Vec::new())], "a graveyard record for collection 9 is left after open"),
        ("a header that does not decode", vec![put(b"bad".to_vec(), vec![0xff])], "key \"bad\": the header does not decode"),
        ("a per-element header that does not decode", vec![put(b"s".to_vec(), hex("32 00 00 00 00 00 00 00 00 01 00"))], "key \"s\": the per-element header does not decode"),
        ("an inline body that does not decode", vec![put(b"inline".to_vec(), hex("31 00 05"))], "key \"inline\": the inline body does not decode"),
        ("JSON that does not parse", vec![put(b"doc".to_vec(), hex("60 00 7b"))], "key \"doc\": the stored JSON does not parse"),
        ("no format marker", vec![delete(FORMAT_MARKER_KEY.to_vec())], "the database has no format marker"),
        ("a marker of another format", vec![put(FORMAT_MARKER_KEY.to_vec(), hex("44 4b 44 42  01 00 00 00  01 00 00 00"))], "which is not a format-2 layout"),
    ];
    for (name, damage, expected) in &cases {
        for step in damage {
            step(&raw);
        }
        let report = check::verify(&raw).unwrap();
        assert!(report.problems.iter().any(|problem| problem.contains(expected)), "{}: expected {:?} among {:#?}", name, expected, report.problems);
        // Put everything back.
        for (key, _) in dump_of(&raw) {
            raw.delete(key).unwrap();
        }
        for (key, value) in &original {
            raw.put(key, value).unwrap();
        }
        let report = check::verify(&raw).unwrap();
        assert!(report.is_clean(), "after undoing {}: {:?}", name, report.problems);
    }
}

// ---------------------------------------------------------------------------
// The rest of the system with per-element data
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_backup_holds_per_element_collections_whole() {
    let db = db_with_two_collections().await;
    db.run(sadd("inline", &["a"])).await;
    let reply = db.run(Request::Backup { name: Some("with-elements".to_string()) }).await;
    let path = match reply {
        Response::String(Some(path)) => PathBuf::from(path),
        other => panic!("BACKUP replied {:?}", other),
    };
    // Changes after the backup are not in it.
    db.run(del("s")).await;
    db.run(hset("h", "later", "v")).await;

    let backup = RocksDBStorage::with_options(&path, &options(2, 2, 4096)).unwrap();
    let report = backup.check().unwrap().unwrap();
    assert!(report.is_clean(), "{:?}", report.problems);
    assert_eq!((report.per_element_collections, report.elements, report.next_cid), (2, 6, Some(1025)));
    let executor = CommandExecutor::new(Arc::new(backup));
    assert_eq!(items(&executor.execute(smembers("s")).await.unwrap()), ["a", "b", "c"]);
    assert_eq!(items(&executor.execute(hgetall("h")).await.unwrap()), ["f0", "v", "f1", "v", "f2", "v"]);
    // The backup is a database of its own: it converts with IDs above its
    // own high-water mark.
    executor.execute(sadd("new", &["1", "2", "3"])).await.unwrap();
    drop(executor);
    let backup = RocksDBStorage::with_options(&path, &options(2, 2, 4096)).unwrap();
    let report = backup.check().unwrap().unwrap();
    assert!(report.is_clean(), "{:?}", report.problems);
    assert_eq!(report.collections.last().map(|collection| collection.body.cid()), Some(1025));
}

#[tokio::test]
async fn the_embedded_api_works_with_per_element_collections() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let members: Vec<String> = (0..300).map(|n| format!("m{:03}", n)).collect();
    let borrowed: Vec<&str> = members.iter().map(String::as_str).collect();
    {
        let database = Database::open_with_options(&path, &options(2, DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES)).unwrap();
        assert_eq!(database.sadd("s", &borrowed).await.unwrap(), 300);
        assert_eq!(database.sadd("s", &borrowed[..10]).await.unwrap(), 0);
        assert_eq!(database.smembers("s").await.unwrap(), members);
        assert!(database.sismember("s", "m299").await.unwrap());
        assert!(!database.sismember("s", "m300").await.unwrap());
        for n in 0..300 {
            assert!(database.hset("h", &format!("f{:03}", n), &format!("v{}", n)).await.unwrap());
        }
        assert!(!database.hset("h", "f000", "changed").await.unwrap());
        assert_eq!(database.hget("h", "f000").await.unwrap(), Some("changed".to_string()));
        assert_eq!(database.hget("h", "f300").await.unwrap(), None);
        assert_eq!(database.hgetall("h").await.unwrap().len(), 300);
        assert_eq!(database.key_type("s").await.unwrap(), Some("set".to_string()));
        assert_eq!(database.execute_str("SCARD s").await.unwrap(), Response::Integer(300));
        database.flush().await.unwrap();
    }
    let storage = RocksDBStorage::with_options(&path, &options(2, DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES)).unwrap();
    let report = storage.check().unwrap().unwrap();
    assert!(report.is_clean(), "{:?}", report.problems);
    assert_eq!((report.per_element_collections, report.elements), (2, 600));
    drop(storage);
    let database = Database::open_with_options(&path, &options(2, DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES)).unwrap();
    assert_eq!(database.smembers("s").await.unwrap(), members);
    assert_eq!(database.hgetall("h").await.unwrap().get("f123"), Some(&"v123".to_string()));
    assert!(database.del("s").await.unwrap());
    assert!(database.del("h").await.unwrap());
    assert!(!database.exists("s").await.unwrap());
}

#[tokio::test]
async fn every_sync_mode_keeps_per_element_collections_across_a_reopen() {
    for sync_mode in [SyncMode::Always, SyncMode::EverySec, SyncMode::No] {
        let mut db = Db::with(StorageOptions { sync_mode, ..options(2, 2, 4096) });
        db.run(sadd("s", &["a", "b", "c"])).await;
        db.run(sadd("gone", &["a", "b", "c"])).await;
        db.run(sadd("emptied", &["a", "b", "c"])).await;
        for n in 0..3 {
            db.run(hset("h", &format!("f{}", n), "v")).await;
        }
        assert_eq!(db.run(del("gone")).await, Response::Integer(1));
        assert_eq!(db.run(srem("emptied", &["a", "b", "c"])).await, Response::Integer(3));
        assert_eq!(db.run(srem("s", &["a"])).await, Response::Integer(1));
        db.storage().flush().await.unwrap();
        db.reopen();
        let report = db.check();
        assert_eq!((report.headers, report.per_element_collections, report.elements), (2, 2, 5), "{:?}", sync_mode);
        assert_eq!(items(&db.run(smembers("s")).await), ["b", "c"], "{:?}", sync_mode);
        assert_eq!(items(&db.run(hgetall("h")).await).len(), 6, "{:?}", sync_mode);
        assert_eq!(db.cmd("EXISTS gone emptied").await, Response::Integer(0), "{:?}", sync_mode);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readers_run_beside_writers_without_seeing_a_broken_collection() {
    // Readers take no lock. While one task converts, shrinks, empties,
    // deletes and overwrites two keys over and over, the others read them.
    // A reader may see any state the key passed through; it must never get
    // an error other than WRONGTYPE, a member that was never added, or a
    // hash value that was never stored.
    let db = Arc::new(Db::new(4, 4096));
    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for reader in 0..3 {
        let (db, stop) = (db.clone(), stop.clone());
        readers.push(tokio::spawn(async move {
            let mut reads = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let request = match (reads + reader) % 6 {
                    0 => smembers("s"),
                    1 => scard("s"),
                    2 => Request::SIsMember { key: "s".to_string(), member: "m3".to_string() },
                    3 => hgetall("h"),
                    4 => Request::HGet { key: "h".to_string(), field: "f3".to_string() },
                    _ => Request::HExists { key: "h".to_string(), field: "f3".to_string() },
                };
                match (&request, db.run(request.clone()).await) {
                    (_, Response::Error(message)) => assert_eq!(message, WRONGTYPE, "{:?}", request),
                    (Request::SMembers { .. }, reply) => {
                        let members = items(&reply);
                        assert!(members.len() <= 12 && members.iter().all(|member| member.starts_with('m')), "{:?}", members);
                        assert!(members.windows(2).all(|pair| pair[0] < pair[1]), "{:?}", members);
                    }
                    (Request::HGetAll { .. }, reply) => {
                        let flat = items(&reply);
                        assert!(flat.len() <= 24 && flat.len().is_multiple_of(2), "{:?}", flat);
                        for pair in flat.chunks(2) {
                            assert!(pair[0].starts_with('f') && pair[1].starts_with("v-"), "{:?}", pair);
                        }
                    }
                    (Request::SCard { .. }, Response::Integer(count)) => assert!((0..=12).contains(&count), "{}", count),
                    (Request::HGet { .. }, Response::Null) => {}
                    (Request::HGet { .. }, Response::String(Some(value))) => assert!(value.starts_with("v-"), "{}", value),
                    (_, Response::Integer(flag)) => assert!(flag == 0 || flag == 1),
                    (request, reply) => panic!("{:?} replied {:?}", request, reply),
                }
                reads += 1;
            }
            reads
        }));
    }
    for round in 0..150 {
        for n in 0..12 {
            assert_eq!(db.run(sadd("s", &[&format!("m{}", n)])).await, Response::Integer(1), "round {}", round);
            assert_eq!(db.run(hset("h", &format!("f{}", n), &format!("v-{}-{}", round, n))).await, Response::Integer(1));
        }
        assert!(db.is_per_element("s") && db.is_per_element("h"));
        match round % 3 {
            0 => {
                for n in 0..12 {
                    assert_eq!(db.run(srem("s", &[&format!("m{}", n)])).await, Response::Integer(1));
                    assert_eq!(db.run(hdel("h", &[&format!("f{}", n)])).await, Response::Integer(1));
                }
            }
            1 => assert_eq!(db.cmd("DEL s h").await, Response::Integer(2)),
            _ => {
                assert_eq!(db.cmd("SET s text").await, Response::Ok);
                assert_eq!(db.cmd("SET h text").await, Response::Ok);
                assert_eq!(db.cmd("DEL s h").await, Response::Integer(2));
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    let mut reads = 0;
    for reader in readers {
        reads += reader.await.unwrap();
    }
    assert!(reads > 100, "the readers read only {} times", reads);
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));
    let counters = db.storage().format2_counters().unwrap();
    assert_eq!((counters.conversions, counters.emptied, counters.teardowns), (300, 100, 200));
}

#[tokio::test]
async fn a_large_collection_is_read_and_changed_one_element_at_a_time() {
    let db = Db::with_defaults();
    let members: Vec<String> = (0..20_000).map(|n| format!("member-{:05}", n)).collect();
    for chunk in members.chunks(1000) {
        assert_eq!(db.run(Request::SAdd { key: "s".to_string(), members: chunk.to_vec() }).await, Response::Integer(1000));
    }
    assert_eq!(db.collection("s"), Some(PerElementBody::Counted(CountedBody { cid: 1, count: 20_000 })));
    assert_eq!(db.run(scard("s")).await, Response::Integer(20_000));
    assert_eq!(items(&db.run(smembers("s")).await), members);
    assert_eq!(db.cmd("SISMEMBER s member-19999").await, Response::Integer(1));
    assert_eq!(db.cmd("SISMEMBER s member-20000").await, Response::Integer(0));
    assert_eq!(db.cmd("SADD s member-00000 member-20000").await, Response::Integer(1));
    assert_eq!(db.cmd("SREM s member-00001 member-30000").await, Response::Integer(1));
    assert_eq!(db.run(scard("s")).await, Response::Integer(20_000));
    assert_eq!(db.check().elements, 20_000);
    assert_eq!(db.run(del("s")).await, Response::Integer(1));
    assert_eq!(db.check().elements, 0);
    assert_eq!(db.run(smembers("s")).await, Response::Array(Vec::new()));
}

// ---------------------------------------------------------------------------
// A real server, killed
// ---------------------------------------------------------------------------

/// A running `diskdb` process serving a format-2 database with
/// `DISKDB_SYNC=always`. It is killed when the value is dropped, so a
/// failing assertion does not leave a server behind.
struct ServerProcess {
    child: Child,
    port: u16,
}

impl ServerProcess {
    fn start(db_path: &Path) -> ServerProcess {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
        command
            .env("DISKDB_PATH", db_path)
            .env("DISKDB_PORT", "0")
            .env("DISKDB_STORAGE_FORMAT", "2")
            .env("DISKDB_SYNC", "always")
            .env_remove("DISKDB_BIND")
            .env_remove("DISKDB_TCP")
            .env_remove("DISKDB_UNIX_SOCKET")
            .env_remove("DISKDB_UNIX_SOCKET_PERM")
            .env_remove("DISKDB_USE_TLS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Owned by `server` from the start, so the child is killed if
        // waiting for the port panics.
        let mut server = ServerProcess { child: command.spawn().unwrap(), port: 0 };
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
    /// Send one command and read the one line of a reply that is not an array.
    fn command(&mut self, command: &str) -> String {
        self.reader.get_mut().write_all(format!("{}\n", command).as_bytes()).unwrap();
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).unwrap();
        assert!(n > 0, "the server closed the connection after {:?}", command);
        line.trim_end().to_string()
    }
}

/// What the kill test has been told is stored.
#[derive(Default)]
struct Acknowledged {
    sets: BTreeMap<String, BTreeSet<String>>,
    hashes: BTreeMap<String, BTreeMap<String, String>>,
    strings: BTreeMap<String, String>,
}

/// Run a workload against a real server that crosses the default thresholds
/// in both directions, on a few keys so that collections are converted,
/// emptied, deleted and overwritten many times. Every reply is checked
/// against the model, so the model is exactly what was acknowledged.
fn kill_workload(client: &mut WireClient, model: &mut Acknowledged, round: usize) {
    let key = format!("set:{}", round % 3);
    let hash = format!("hash:{}", round % 2);
    // 150 members in three commands: past 128 entries on the third.
    for part in 0..3 {
        let members: Vec<String> = (0..50).map(|n| format!("r{}-m{}", round, part * 50 + n)).collect();
        let known = model.sets.entry(key.clone()).or_default();
        let new = members.iter().filter(|member| known.insert((*member).clone())).count();
        assert_eq!(client.command(&format!("SADD {} {}", key, members.join(" "))), new.to_string(), "SADD {}", key);
    }
    // A hash that passes 4096 bytes with a few long values.
    for n in 0..6 {
        let (field, value) = (format!("f{}", n), format!("r{}-{}", round, "v".repeat(900)));
        let fields = model.hashes.entry(hash.clone()).or_default();
        let new = fields.insert(field.clone(), value.clone()).is_none();
        assert_eq!(client.command(&format!("HSET {} {} {}", hash, field, value)), (new as u8).to_string(), "HSET {}", hash);
    }
    match round % 4 {
        // Shrink the set, element by element.
        0 => {
            for n in 0..40 {
                let member = format!("r{}-m{}", round, n);
                let removed = model.sets.get_mut(&key).is_some_and(|members| members.remove(&member));
                assert_eq!(client.command(&format!("SREM {} {}", key, member)), (removed as u8).to_string());
            }
        }
        // Empty the set, in a few commands.
        1 => {
            let members: Vec<String> = model.sets.remove(&key).unwrap_or_default().into_iter().collect();
            for chunk in members.chunks(64) {
                assert_eq!(client.command(&format!("SREM {} {}", key, chunk.join(" "))), chunk.len().to_string());
            }
        }
        // Delete both.
        2 => {
            let existed = model.sets.remove(&key).is_some() as u8 + model.hashes.remove(&hash).is_some() as u8;
            assert_eq!(client.command(&format!("DEL {} {}", key, hash)), existed.to_string());
        }
        // Overwrite the hash with a string, and remove some fields first.
        _ => {
            assert_eq!(client.command(&format!("HDEL {} f0 f1 missing", hash)), "2");
            model.hashes.remove(&hash);
            assert_eq!(client.command(&format!("SET {} round-{}", hash, round)), "OK");
            model.strings.insert(hash.clone(), format!("round-{}", round));
        }
    }
}

#[tokio::test]
async fn a_killed_server_loses_no_acknowledged_write_and_leaves_no_half_removed_collection() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let mut model = Acknowledged::default();
    let mut seen: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let mut highest = 0;

    // Three lives. Each ends with SIGKILL right after the last reply.
    for life in 0..3 {
        let server = ServerProcess::start(&path);
        let mut client = server.connect();
        for round in life * 5..life * 5 + 5 {
            // A string left under a hash key makes the next HSET a
            // WRONGTYPE error: clear it first.
            for key in model.strings.keys().cloned().collect::<Vec<_>>() {
                assert_eq!(client.command(&format!("DEL {}", key)), "1");
                model.strings.remove(&key);
            }
            kill_workload(&mut client, &mut model, round);
        }
        server.kill();

        // Look at what the crash left, with the checker and with commands.
        let storage = Arc::new(RocksDBStorage::with_options(&path, &options(2, DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES)).unwrap());
        let report = storage.check().unwrap().unwrap();
        assert!(report.is_clean(), "life {}: {:#?}", life, report.problems);
        // Collection IDs: one that was seen before still belongs to the
        // same key, and a new one is above every one seen before.
        for collection in &report.collections {
            let cid = collection.body.cid();
            match seen.get(&cid) {
                Some(owner) => assert_eq!(owner, &collection.key, "collection ID {} changed hands", cid),
                None => {
                    assert!(cid > highest, "life {}: collection ID {} is new but not above {}", life, cid, highest);
                    seen.insert(cid, collection.key.clone());
                }
            }
        }
        highest = highest.max(seen.keys().next_back().copied().unwrap_or(0));
        assert!(report.next_cid.is_some_and(|next| next > highest));
        // Each life reserves a new block, so its IDs start above the last one's.
        assert!(highest >= life as u64 * CID_BLOCK, "life {}: highest ID {}", life, highest);

        let executor = CommandExecutor::new(storage.clone());
        for (key, members) in &model.sets {
            let stored: BTreeSet<String> = items(&executor.execute(smembers(key)).await.unwrap()).into_iter().collect();
            assert_eq!(&stored, members, "life {}: set {}", life, key);
            assert_eq!(executor.execute(scard(key)).await.unwrap(), Response::Integer(members.len() as i64));
        }
        for (key, fields) in &model.hashes {
            let flat = items(&executor.execute(hgetall(key)).await.unwrap());
            let stored: BTreeMap<String, String> = flat.chunks(2).map(|pair| (pair[0].clone(), pair[1].clone())).collect();
            assert_eq!(&stored, fields, "life {}: hash {}", life, key);
        }
        for (key, value) in &model.strings {
            assert_eq!(executor.execute(Request::Get { key: key.clone() }).await.unwrap(), text(value));
        }
        let live = model.sets.len() + model.hashes.len() + model.strings.len();
        assert_eq!(report.headers as usize, live, "life {}: keys nobody was told about", life);
        let per_element = report.per_element_collections;
        assert!(life > 0 || per_element > 0, "the workload never crossed a threshold");
    }
    assert!(seen.len() >= 6, "only {} per-element collections were ever seen", seen.len());
}

//! Per-element sorted sets and streams of storage format 2.
//!
//! What is here:
//!
//! - golden bytes for the per-element forms (specification sections 23.7
//!   and 23.8), produced by the real commands;
//! - every sorted-set and stream command in both encodings, against
//!   format 1: scores of every kind, ties, windows from both ends, stream
//!   IDs and bounds of every form;
//! - the thresholds, the rule that a collection never goes back to inline,
//!   and the rule that a `FREEFORM` stream stays inline at any size;
//! - that a scan of one part of a sorted set never returns a record of the
//!   other part or of a neighbouring collection;
//! - the stream's last ID in the header;
//! - the consistency checker for both types, one violation at a time, and
//!   commands on damaged element records (errors, never panics);
//! - removal by DEL, SET, the `Storage` methods and expiry; readers beside
//!   a writer.

use diskdb::clock::ManualClock;
use diskdb::commands::CommandExecutor;
use diskdb::config::SyncMode;
use diskdb::data_types::{DataType, StreamEntry};
use diskdb::protocol::{Request, Response};
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::v2::check::{self, CheckReport};
use diskdb::storage::v2::cid::encode_next_cid;
use diskdb::storage::v2::elements::PartScan;
use diskdb::storage::v2::header::{per_element_record, CountedBody, PerElementBody, StreamBody, ValueType};
use diskdb::storage::v2::keys::{self, PART_MAIN, PART_SCORE_INDEX};
use diskdb::storage::v2::{DEFAULT_INLINE_MAX_BYTES, DEFAULT_INLINE_MAX_ENTRIES};
use diskdb::storage::Storage;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use tempfile::TempDir;

const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";
const CORRUPT: &str = "Corrupt or unsupported record";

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

    /// A new database whose first collection ID will be `first_cid`.
    fn starting_at(first_cid: u64, entries: usize) -> Db {
        let mut db = Db::new(entries, DEFAULT_INLINE_MAX_BYTES);
        db.raw(|raw| raw.put(keys::NEXT_CID_KEY, encode_next_cid(first_cid)).unwrap());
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

    /// Every stored record.
    fn dump(&mut self) -> Records {
        self.raw(dump_of)
    }

    fn report(&self) -> CheckReport {
        self.storage().check().unwrap().expect("a format-2 database has a checker")
    }

    /// Run the consistency checker and insist that it finds nothing.
    fn check(&self) -> CheckReport {
        let report = self.report();
        assert!(report.is_clean(), "{:#?}", report.problems);
        report
    }

    /// The per-element collection stored at `key`, from the checker's report.
    fn collection(&self, key: &str) -> Option<PerElementBody> {
        self.check().collections.iter().find(|collection| collection.key == key.as_bytes()).map(|collection| collection.body)
    }

    fn cid(&self, key: &str) -> u64 {
        self.collection(key).unwrap_or_else(|| panic!("{:?} is not stored per element", key)).cid()
    }

    fn is_per_element(&self, key: &str) -> bool {
        self.collection(key).is_some()
    }

    fn conversions(&self) -> u64 {
        self.storage().format2_counters().expect("a format-2 database").conversions
    }
}

fn text(value: &str) -> Response {
    Response::String(Some(value.to_string()))
}

fn error_text(reply: &Response) -> &str {
    match reply {
        Response::Error(message) => message,
        other => panic!("expected an error, got {:?}", other),
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn zadd(key: &str, pairs: &[(f64, &str)]) -> Request {
    Request::ZAdd { key: key.to_string(), members: pairs.iter().map(|(score, member)| (*score, member.to_string())).collect() }
}

fn zrem(key: &str, members: &[&str]) -> Request {
    Request::ZRem { key: key.to_string(), members: strings(members) }
}

fn zrange(key: &str, start: i64, stop: i64, with_scores: bool) -> Request {
    Request::ZRange { key: key.to_string(), start, stop, with_scores }
}

fn zscore(key: &str, member: &str) -> Request {
    Request::ZScore { key: key.to_string(), member: member.to_string() }
}

fn zcard(key: &str) -> Request {
    Request::ZCard { key: key.to_string() }
}

fn xadd(key: &str, id: &str, fields: &[(&str, &str)]) -> Request {
    Request::XAdd {
        key: key.to_string(),
        id: id.to_string(),
        fields: fields.iter().map(|(field, value)| (field.to_string(), value.to_string())).collect(),
    }
}

fn xrange(key: &str, start: &str, end: &str, count: Option<usize>) -> Request {
    Request::XRange { key: key.to_string(), start: start.to_string(), end: end.to_string(), count }
}

fn xlen(key: &str) -> Request {
    Request::XLen { key: key.to_string() }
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

fn marker_record() -> (Vec<u8>, Vec<u8>) {
    (hex("00 64 69 73 6b 64 62 00 66 6f 72 6d 61 74"), hex("44 4b 44 42  02 00 00 00  02 00 00 00"))
}

fn stream_id_suffix(ms: u64, seq: u64) -> Vec<u8> {
    [ms.to_be_bytes(), seq.to_be_bytes()].concat()
}

fn index_suffix(score: f64, member: &[u8]) -> Vec<u8> {
    let score8 = diskdb::storage::v2::codec::encode_score(score).unwrap();
    [&score8.to_be_bytes()[..], member].concat()
}

/// Run `script` on a format-1 database and on format-2 databases with
/// thresholds from "everything is per element" to "nothing is", and insist
/// on the same reply to every request and a clean check after every step.
/// At the end of the script no key may be left.
async fn agrees_with_format_1(script: &[Request], clock_ms: u64) {
    let format1 = Db::format1();
    format1.clock.set(clock_ms);
    let mut expected = Vec::new();
    for request in script {
        expected.push(format1.run(request.clone()).await);
    }
    assert!(expected.iter().any(|reply| *reply == Response::Error(WRONGTYPE.to_string())));

    for (entries, bytes) in [(0, 0), (1, 16), (2, 4096), (4, 64), (9, 100_000), (DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES), (1 << 20, 1 << 30)] {
        let db = Db::new(entries, bytes);
        db.clock.set(clock_ms);
        for (index, request) in script.iter().enumerate() {
            let reply = db.run(request.clone()).await;
            assert_eq!(reply, expected[index], "thresholds {}/{}, step {}: {:?}", entries, bytes, index, request);
            db.check();
        }
        assert_eq!(db.conversions() > 0, entries < DEFAULT_INLINE_MAX_ENTRIES, "thresholds {}/{}", entries, bytes);
        let report = db.check();
        assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));
    }
}

// ---------------------------------------------------------------------------
// Golden bytes (specification sections 23.7 and 23.8)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_per_element_sorted_set_has_the_golden_bytes() {
    // 23.7, inline.
    let mut db = Db::with_defaults();
    assert_eq!(db.cmd("ZADD lb 200 bob 100 alice").await, Response::Integer(2));
    assert_eq!(
        db.dump(),
        vec![
            marker_record(),
            (b"lb".to_vec(), hex("51 00 02  c0 59 00 00 00 00 00 00  05 61 6c 69 63 65  c0 69 00 00 00 00 00 00  03 62 6f 62")),
        ]
    );

    // 23.7, per element, collection 10. The specification's example leaves
    // out the directory record, which every per-element collection has.
    let mut db = Db::starting_at(10, 1);
    assert_eq!(db.cmd("ZADD lb 200 bob 100 alice").await, Response::Integer(2));
    let next_cid = (keys::NEXT_CID_KEY.to_vec(), hex("00 00 00 00 00 00 04 0a"));
    let expected = vec![
        (hex("00 01  00 00 00 00 00 00 00 0a  00  61 6c 69 63 65"), hex("c0 59 00 00 00 00 00 00")),
        (hex("00 01  00 00 00 00 00 00 00 0a  00  62 6f 62"), hex("c0 69 00 00 00 00 00 00")),
        (hex("00 01  00 00 00 00 00 00 00 0a  01  c0 59 00 00 00 00 00 00  61 6c 69 63 65"), Vec::new()),
        (hex("00 01  00 00 00 00 00 00 00 0a  01  c0 69 00 00 00 00 00 00  62 6f 62"), Vec::new()),
        (hex("00 02 6c 62"), hex("00 00 00 00 00 00 00 0a")),
        marker_record(),
        next_cid.clone(),
        (b"lb".to_vec(), hex("52 00  00 00 00 00 00 00 00 0a  02")),
    ];
    assert_eq!(db.dump(), expected);
    assert_eq!(items(&db.cmd("ZRANGE lb 0 -1 WITHSCORES").await), ["alice", "100", "bob", "200"]);

    // The members with the scores -0 and 0 of the same section.
    assert_eq!(db.cmd("ZADD lb -0 z 0 y").await, Response::Integer(2));
    let records = db.dump();
    assert_eq!(records.len(), 12);
    // `ZADD` stores the `-0` it is given as `0`.
    assert!(records.contains(&(hex("00 01  00 00 00 00 00 00 00 0a  01  80 00 00 00 00 00 00 00  7a"), Vec::new())));
    assert!(records.contains(&(hex("00 01  00 00 00 00 00 00 00 0a  01  80 00 00 00 00 00 00 00  79"), Vec::new())));
    assert!(records.contains(&(hex("00 01  00 00 00 00 00 00 00 0a  00  7a"), hex("80 00 00 00 00 00 00 00"))));
    assert!(records.contains(&(b"lb".to_vec(), hex("52 00  00 00 00 00 00 00 00 0a  04"))));
    assert_eq!(items(&db.cmd("ZRANGE lb 0 -1 WITHSCORES").await), ["y", "0", "z", "0", "alice", "100", "bob", "200"]);
    assert_eq!(db.cmd("ZREM lb z y").await, Response::Integer(2));
    assert_eq!(db.dump(), expected);

    // A changed score moves the index record and rewrites the primary; the
    // header is not touched. 50.0 is 4049000000000000.
    assert_eq!(db.cmd("ZADD lb 50 bob").await, Response::Integer(0));
    let moved = vec![
        (hex("00 01  00 00 00 00 00 00 00 0a  00  61 6c 69 63 65"), hex("c0 59 00 00 00 00 00 00")),
        (hex("00 01  00 00 00 00 00 00 00 0a  00  62 6f 62"), hex("c0 49 00 00 00 00 00 00")),
        (hex("00 01  00 00 00 00 00 00 00 0a  01  c0 49 00 00 00 00 00 00  62 6f 62"), Vec::new()),
        (hex("00 01  00 00 00 00 00 00 00 0a  01  c0 59 00 00 00 00 00 00  61 6c 69 63 65"), Vec::new()),
        (hex("00 02 6c 62"), hex("00 00 00 00 00 00 00 0a")),
        marker_record(),
        next_cid.clone(),
        (b"lb".to_vec(), hex("52 00  00 00 00 00 00 00 00 0a  02")),
    ];
    assert_eq!(db.dump(), moved);
    assert_eq!(items(&db.cmd("ZRANGE lb 0 -1").await), ["bob", "alice"]);

    // Removing one member removes both of its records.
    assert_eq!(db.cmd("ZREM lb alice").await, Response::Integer(1));
    assert_eq!(
        db.dump(),
        vec![moved[1].clone(), moved[2].clone(), moved[4].clone(), marker_record(), next_cid.clone(), (b"lb".to_vec(), hex("52 00  00 00 00 00 00 00 00 0a  01"))]
    );
    // Removing the last one leaves nothing of the sorted set.
    assert_eq!(db.cmd("ZREM lb bob").await, Response::Integer(1));
    assert_eq!(db.dump(), vec![marker_record(), next_cid]);
}

#[tokio::test]
async fn a_per_element_stream_has_the_golden_bytes() {
    // 23.8, inline.
    let mut db = Db::with_defaults();
    assert_eq!(db.cmd("XADD ev 1700000000000-0 temp 21").await, text("1700000000000-0"));
    assert_eq!(
        db.dump(),
        vec![
            marker_record(),
            (b"ev".to_vec(), hex("71 00 01  0f 31 37 30 30 30 30 30 30 30 30 30 30 30 2d 30  01  04 74 65 6d 70  02 32 31")),
        ]
    );

    // 23.8, per element, collection 11, holding only that entry: nothing
    // is kept inline. The example leaves out the directory record.
    let mut db = Db::starting_at(11, 0);
    assert_eq!(db.cmd("XADD ev 1700000000000-0 temp 21").await, text("1700000000000-0"));
    let next_cid = (keys::NEXT_CID_KEY.to_vec(), hex("00 00 00 00 00 00 04 0b"));
    let entry = (
        hex("00 01  00 00 00 00 00 00 00 0b  00  00 00 01 8b cf e5 68 00  00 00 00 00 00 00 00 00"),
        hex("01  04 74 65 6d 70  02 32 31"),
    );
    let directory = (hex("00 02 65 76"), hex("00 00 00 00 00 00 00 0b"));
    assert_eq!(
        db.dump(),
        vec![
            entry.clone(),
            directory.clone(),
            marker_record(),
            next_cid.clone(),
            (b"ev".to_vec(), hex("72 00  00 00 00 00 00 00 00 0b  01  00 00 01 8b cf e5 68 00  00 00 00 00 00 00 00 00")),
        ]
    );
    assert_eq!(items(&db.cmd("XRANGE ev - +").await), ["1700000000000-0", "temp", "21"]);

    // One more entry: one record and the header, with the new last ID.
    // Fields are stored as they were written: in that order, and a
    // repeated one each time.
    assert_eq!(db.run(xadd("ev", "1700000000000-*", &[("temp", "0"), ("hum", "40"), ("temp", "22")])).await, text("1700000000000-1"));
    assert_eq!(
        db.dump(),
        vec![
            entry,
            (
                hex("00 01  00 00 00 00 00 00 00 0b  00  00 00 01 8b cf e5 68 00  00 00 00 00 00 00 00 01"),
                hex("03  04 74 65 6d 70  01 30  03 68 75 6d  02 34 30  04 74 65 6d 70  02 32 32"),
            ),
            directory,
            marker_record(),
            next_cid.clone(),
            (b"ev".to_vec(), hex("72 00  00 00 00 00 00 00 00 0b  02  00 00 01 8b cf e5 68 00  00 00 00 00 00 00 00 01")),
        ]
    );
    assert_eq!(items(&db.cmd("XRANGE ev - +").await), ["1700000000000-0", "temp", "21", "1700000000000-1", "temp", "0", "hum", "40", "temp", "22"]);

    // DEL leaves nothing of it.
    assert_eq!(db.cmd("DEL ev").await, Response::Integer(1));
    assert_eq!(db.dump(), vec![marker_record(), next_cid]);
}

// ---------------------------------------------------------------------------
// Sorted sets against format 1
// ---------------------------------------------------------------------------

const ODD: [&str; 10] = ["", " ", "a b", "line\nbreak", "\0nul", "\u{e9}t\u{e9}", "\u{1f600}", "a", "aa", "b"];

const WINDOWS: [(i64, i64); 22] = [
    (0, -1),
    (0, 0),
    (1, 2),
    (-1, -1),
    (-2, -1),
    (-3, 1),
    (-1, 0),
    (2, 1),
    (3, 3),
    (0, 4),
    (4, 100),
    (7, -2),
    (-4, -2),
    (-100, 100),
    (-100, -99),
    (100, 200),
    (5, 5),
    (-6, 8),
    (9, -1),
    (i64::MIN, i64::MAX),
    (i64::MAX, i64::MIN),
    (i64::MIN, 0),
];

fn sorted_set_script() -> Vec<Request> {
    let key = |name: &str| name.to_string();
    let mut script = vec![
        // Nothing there.
        zrange("z", 0, -1, true),
        zscore("z", "a"),
        zcard("z"),
        zrem("z", &["a"]),
        Request::Type { key: key("z") },
    ];
    let look = |script: &mut Vec<Request>| {
        for (start, stop) in WINDOWS {
            script.push(zrange("z", start, stop, false));
            script.push(zrange("z", start, stop, true));
        }
        script.push(zcard("z"));
        script.push(Request::Type { key: key("z") });
    };
    // One member at a time, with ties on the score 2.
    for (index, member) in ODD.into_iter().enumerate() {
        script.push(zadd("z", &[((index % 3) as f64, member)]));
        script.push(zrange("z", 0, -1, true));
        script.push(zcard("z"));
    }
    look(&mut script);
    // Scores of every kind. A member named twice gets its last score.
    let special: [(f64, &str); 16] = [
        (f64::INFINITY, "inf"),
        (f64::NEG_INFINITY, "-inf"),
        (0.0, "zero"),
        (-0.0, "minus zero"),
        (-0.0, "another minus zero"),
        (f64::MAX, "max"),
        (f64::MIN, "min"),
        (f64::MIN_POSITIVE, "smallest normal"),
        (5e-324, "smallest subnormal"),
        (-5e-324, "negative subnormal"),
        (2.2250738585072009e-308, "largest subnormal"),
        (1e21, "1e21"),
        (0.1 + 0.2, "0.30000000000000004"),
        (-1.5, "-1.5"),
        (123456789.125, "fraction"),
        (9007199254740993.0, "above 2^53"),
    ];
    script.push(zadd("z", &special));
    look(&mut script);
    for (_, member) in special {
        script.push(zscore("z", member));
    }
    for member in ODD {
        script.push(zscore("z", member));
    }
    script.push(zscore("z", "not there"));
    // The same scores again write nothing; changed scores move members.
    script.push(zadd("z", &special));
    script.push(zadd("z", &[(1.0, "a"), (7.0, "a"), (7.0, "aa"), (f64::INFINITY, "zero"), (0.0, "inf"), (3.0, "new")]));
    look(&mut script);
    script.push(zadd("z", &[(0.0, "minus zero"), (-0.0, "zero"), (f64::NEG_INFINITY, "max"), (5e-324, "min")]));
    look(&mut script);
    script.push(zscore("z", "zero"));
    script.push(zscore("z", "minus zero"));
    // Removal: absent members, a member named twice, then all of them.
    script.push(zrem("z", &["not there"]));
    script.push(zrem("z", &["a", "a", "", "not there", "inf"]));
    look(&mut script);
    script.push(zscore("z", "a"));
    // Other types at the key and at another.
    script.push(Request::Set { key: key("text"), value: key("v") });
    script.push(zadd("text", &[(1.0, "a")]));
    script.push(zrem("text", &["a"]));
    script.push(zrange("text", 0, -1, false));
    script.push(zscore("text", "a"));
    script.push(zcard("text"));
    script.push(Request::Get { key: key("z") });
    script.push(Request::SAdd { key: key("z"), members: strings(&["a"]) });
    script.push(Request::XLen { key: key("z") });
    script.push(Request::Exists { keys: vec![key("z"), key("text")] });
    // SET over the sorted set, and a sorted set where a string was deleted.
    script.push(Request::Set { key: key("z"), value: key("now a string") });
    script.push(zcard("z"));
    script.push(del("z"));
    script.push(zadd("z", &[(1.0, "one"), (2.0, "two"), (3.0, "three"), (4.0, "four"), (5.0, "five")]));
    look(&mut script);
    // Everything out, in two steps; the key goes with the last member.
    script.push(zrem("z", &["one", "two", "three", "four"]));
    script.push(zrange("z", 0, -1, true));
    script.push(zrem("z", &["five", "six"]));
    script.push(Request::Type { key: key("z") });
    script.push(zrange("z", 0, -1, true));
    // A request with no members creates an empty sorted set, which the
    // next removal deletes.
    script.push(zadd("z", &[]));
    script.push(Request::Type { key: key("z") });
    script.push(zcard("z"));
    script.push(zadd("z", &[]));
    script.push(zrem("z", &["a"]));
    script.push(Request::Type { key: key("z") });
    script.push(del("text"));
    script.push(Request::Exists { keys: vec![key("z"), key("text")] });
    script
}

#[tokio::test]
async fn every_sorted_set_command_agrees_with_format_1_in_both_encodings() {
    agrees_with_format_1(&sorted_set_script(), 0).await;
}

#[tokio::test]
async fn scores_print_as_format_1_prints_them_and_order_as_numbers() {
    let db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    let scores: Vec<(f64, String)> = [
        (f64::NEG_INFINITY, "-inf"),
        (f64::MIN, ""),
        (-1.5, "-1.5"),
        (-5e-324, ""),
        // `ZADD` stores `-0` as `0`: a tie with the next, in member order.
        (-0.0, "0"),
        (0.0, "0"),
        (5e-324, ""),
        (0.1, "0.1"),
        (1.0, "1"),
        (100.0, "100"),
        (1e21, "1000000000000000000000"),
        (f64::MAX, ""),
        (f64::INFINITY, "inf"),
    ]
    .into_iter()
    // The three with hundreds of digits are not written out here.
    .map(|(score, printed): (f64, &str)| (score, if printed.is_empty() { score.to_string() } else { printed.to_string() }))
    .collect();
    assert!(scores[11].1.starts_with("17976931348623157") && scores[11].1.len() == 309, "{}", scores[11].1);
    assert_eq!(scores[1].1, format!("-{}", scores[11].1));
    assert!(scores[6].1.starts_with("0.000") && scores[6].1.ends_with("0005") && scores[6].1.len() == 326, "{}", scores[6].1);
    assert_eq!(scores[3].1, format!("-{}", scores[6].1));
    // Added in reverse, so the order is the index's and not the arrival's.
    for (index, (score, _)) in scores.iter().enumerate().rev() {
        assert_eq!(db.run(zadd("z", &[(*score, format!("m{:02}", index).as_str())])).await, Response::Integer(1));
    }
    assert!(db.is_per_element("z"));
    let reply = items(&db.run(zrange("z", 0, -1, true)).await);
    let expected: Vec<String> =
        scores.iter().enumerate().flat_map(|(index, (_, printed))| [format!("m{:02}", index), printed.clone()]).collect();
    assert_eq!(reply, expected);
    for (index, (score, printed)) in scores.iter().enumerate() {
        assert_eq!(db.run(zscore("z", &format!("m{:02}", index))).await, text(printed));
        if !(*score == 0.0 && score.is_sign_negative()) {
            assert_eq!(score.to_string(), *printed, "the text is Rust's Display of the score");
        }
    }
    // The same members in format 1.
    let format1 = Db::format1();
    for (index, (score, _)) in scores.iter().enumerate() {
        format1.run(zadd("z", &[(*score, format!("m{:02}", index).as_str())])).await;
    }
    assert_eq!(items(&format1.run(zrange("z", 0, -1, true)).await), expected);
    // NaN never arrives: the executor refuses it, and nothing is written.
    assert!(error_text(&db.run(zadd("z", &[(1.0, "ok"), (f64::NAN, "nan")])).await).contains("ERR value is not a valid float"));
    assert_eq!(db.run(zcard("z")).await, Response::Integer(13));
    db.check();
}

#[tokio::test]
async fn a_window_of_a_large_sorted_set_is_read_from_either_end() {
    // 301 members in 7 score groups: most of the order is decided by the
    // member bytes. Format 1 is the model.
    let format1 = Db::format1();
    let db = Db::with_defaults();
    let members: Vec<(f64, String)> = (0..301).map(|n| (((n * 37) % 7) as f64 - 3.0, format!("member-{:03}", (n * 113) % 301))).collect();
    for side in [&format1, &db] {
        let request = Request::ZAdd { key: "z".to_string(), members: members.clone() };
        assert_eq!(side.run(request).await, Response::Integer(301));
        // Some scores change afterwards, one member leaves.
        assert_eq!(side.cmd("ZADD z 2.5 member-000 -9 member-150 9 member-300").await, Response::Integer(0));
        assert_eq!(side.cmd("ZREM z member-077").await, Response::Integer(1));
    }
    assert_eq!(db.collection("z"), Some(PerElementBody::Counted(CountedBody { cid: 1, count: 300 })));
    let edges = [-400, -301, -300, -299, -152, -151, -150, -149, -2, -1, 0, 1, 2, 148, 149, 150, 151, 152, 298, 299, 300, 301, 400];
    let mut compared = 0;
    let mut longest = 0;
    for start in edges {
        for stop in edges {
            for with_scores in [false, true] {
                let request = zrange("z", start, stop, with_scores);
                let expected = format1.run(request.clone()).await;
                assert_eq!(db.run(request).await, expected, "ZRANGE z {} {} (scores: {})", start, stop, with_scores);
                compared += 1;
                longest = longest.max(items(&expected).len());
            }
        }
    }
    assert_eq!((compared, longest), (23 * 23 * 2, 600));
    assert_eq!(items(&db.cmd("ZRANGE z 0 1 WITHSCORES").await), ["member-150", "-9", "member-007", "-3"]);
    assert_eq!(items(&db.cmd("ZRANGE z -1 -1 WITHSCORES").await), ["member-300", "9"]);
    assert_eq!(db.cmd("ZCARD z").await, Response::Integer(300));
    db.check();
}

// ---------------------------------------------------------------------------
// Thresholds and conversion
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_sorted_set_is_inline_up_to_the_thresholds_and_per_element_above_them() {
    // By entries.
    let mut db = Db::new(3, DEFAULT_INLINE_MAX_BYTES);
    assert_eq!(db.cmd("ZADD z 1 a 2 b 3 c").await, Response::Integer(3));
    assert!(!db.is_per_element("z"));
    // A changed score is not a new entry.
    assert_eq!(db.cmd("ZADD z 9 a").await, Response::Integer(0));
    assert!(!db.is_per_element("z"));
    assert_eq!(db.cmd("ZADD z 4 d").await, Response::Integer(1));
    assert_eq!(db.collection("z"), Some(PerElementBody::Counted(CountedBody { cid: 1, count: 4 })));
    assert_eq!(db.check().elements, 8, "a primary and an index record per member");
    assert_eq!(items(&db.cmd("ZRANGE z 0 -1 WITHSCORES").await), ["b", "2", "c", "3", "d", "4", "a", "9"]);

    // It never goes back to inline, down to one member.
    assert_eq!(db.cmd("ZREM z a b c").await, Response::Integer(3));
    assert_eq!(db.collection("z"), Some(PerElementBody::Counted(CountedBody { cid: 1, count: 1 })));
    assert_eq!(db.check().elements, 2);
    assert_eq!(db.cmd("ZCARD z").await, Response::Integer(1));
    // The last member takes the header and the directory record with it.
    assert_eq!(db.cmd("ZREM z d").await, Response::Integer(1));
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));
    assert_eq!(db.storage().format2_counters().unwrap().emptied, 1);
    assert_eq!(db.dump().len(), 2, "the marker and the collection ID record");
    // The next sorted set at the key starts inline, and gets a new ID when it grows.
    assert_eq!(db.cmd("ZADD z 1 a").await, Response::Integer(1));
    assert!(!db.is_per_element("z"));
    assert_eq!(db.cmd("ZADD z 1 b 1 c 1 d").await, Response::Integer(3));
    assert!(db.cid("z") > 1);

    // By bytes: the whole inline record may be 64 bytes long. A member of
    // 50 bytes makes a record of 2 + 1 + 8 + 1 + 50 = 62 bytes.
    let db = Db::new(100, 64);
    let long = "x".repeat(50);
    assert_eq!(db.run(zadd("z", &[(1.0, long.as_str())])).await, Response::Integer(1));
    assert!(!db.is_per_element("z"));
    // Two more bytes exactly fill it; one more is over.
    let db = Db::new(100, 64);
    assert_eq!(db.run(zadd("z", &[(1.0, "x".repeat(52).as_str())])).await, Response::Integer(1));
    assert!(!db.is_per_element("z"));
    let db = Db::new(100, 64);
    assert_eq!(db.run(zadd("z", &[(1.0, "x".repeat(53).as_str())])).await, Response::Integer(1));
    assert!(db.is_per_element("z"));
    assert_eq!(db.run(zscore("z", &"x".repeat(53))).await, text("1"));
}

#[tokio::test]
async fn either_encoding_of_a_sorted_set_or_stream_works_whatever_the_thresholds_are_now() {
    let mut db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    db.clock.set(50);
    assert_eq!(db.cmd("ZADD big 1 a 2 b 3 c").await, Response::Integer(3));
    assert_eq!(db.cmd("ZADD small 1 a").await, Response::Integer(1));
    for _ in 0..3 {
        db.cmd("XADD bigx * f v").await;
    }
    db.cmd("XADD smallx * f v").await;
    assert!(db.is_per_element("big") && db.is_per_element("bigx"));
    // Opened with thresholds that would keep everything inline: the
    // per-element ones stay as they are and work.
    db.options.inline_max_entries = 1000;
    db.reopen();
    assert_eq!(db.cmd("ZADD big 0 d").await, Response::Integer(1));
    assert_eq!(items(&db.cmd("ZRANGE big 0 -1").await), ["d", "a", "b", "c"]);
    assert_eq!(db.cmd("XADD bigx * f v").await, text("50-3"));
    assert_eq!(db.cmd("XLEN bigx").await, Response::Integer(4));
    assert!(db.is_per_element("big") && db.is_per_element("bigx"));
    for n in 0..5 {
        db.cmd(&format!("ZADD small {} m{}", n, n)).await;
        db.cmd("XADD smallx * f v").await;
    }
    assert!(!db.is_per_element("small") && !db.is_per_element("smallx"));
    // Opened with thresholds below their size: an inline one stays inline
    // until a write changes it.
    db.options.inline_max_entries = 0;
    db.reopen();
    assert_eq!(db.cmd("ZCARD small").await, Response::Integer(6));
    assert_eq!(db.cmd("XLEN smallx").await, Response::Integer(6));
    assert_eq!(db.cmd("ZADD small 1 a").await, Response::Integer(0), "nothing changes, nothing is written");
    assert!(!db.is_per_element("small") && !db.is_per_element("smallx"));
    assert_eq!(db.cmd("ZREM small m0").await, Response::Integer(1));
    assert_eq!(db.cmd("XADD smallx * f v").await, text("50-6"));
    assert_eq!(db.collection("small"), Some(PerElementBody::Counted(CountedBody { cid: db.cid("small"), count: 5 })));
    assert_eq!(
        db.collection("smallx"),
        Some(PerElementBody::Stream(StreamBody { cid: db.cid("smallx"), count: 7, last_ms: 50, last_seq: 6 }))
    );
    assert_eq!(items(&db.cmd("ZRANGE small 0 -1").await), ["a", "m1", "m2", "m3", "m4"]);
    assert_eq!(items(&db.cmd("XRANGE smallx 50-5 +").await), ["50-5", "f", "v", "50-6", "f", "v"]);
}

// ---------------------------------------------------------------------------
// The two parts of a sorted set, and its neighbours
// ---------------------------------------------------------------------------

/// Every `(suffix, value)` of one part, forwards and backwards.
fn part_records(db: &rocksdb::DB, cid: u64, part: u8) -> Records {
    let mut scan = PartScan::new(db, cid, part);
    let mut forwards = Vec::new();
    scan.first();
    while let Some((suffix, value)) = scan.current().unwrap() {
        forwards.push((suffix.to_vec(), value.to_vec()));
        scan.next();
    }
    let mut backwards = Vec::new();
    scan.last();
    while let Some((suffix, value)) = scan.current().unwrap() {
        backwards.push((suffix.to_vec(), value.to_vec()));
        scan.prev();
    }
    backwards.reverse();
    assert_eq!(forwards, backwards, "collection {} part {}", cid, part);
    forwards
}

#[tokio::test]
async fn a_scan_of_one_part_of_a_sorted_set_never_returns_the_other_part_or_a_neighbour() {
    // Sorted sets 1, 2 and 3 with a stream (4) and a sorted set (5) behind
    // them. The members are chosen to look like the keys around them: an
    // empty one, single bytes that are part numbers, eight bytes that are a
    // score followed by a name (a primary key that reads like an index
    // key), and bytes that sort last.
    let mut db = Db::new(0, 0);
    db.clock.set(7);
    let members: [&str; 7] = ["", "\u{0}", "\u{1}", "\u{1}\u{0}", "@Y\u{0}\u{0}\u{0}\u{0}\u{0}\u{0}alice", "m", "\u{7f}\u{7f}\u{7f}\u{7f}\u{7f}\u{7f}\u{7f}\u{7f}\u{7f}"];
    // The scores include the smallest and the greatest, so the index part
    // of each sorted set begins and ends as close to its neighbours as a
    // key can.
    let scores = [f64::NEG_INFINITY, -1.0, -5e-324, 0.0, 1.0, f64::MAX, f64::INFINITY];
    for (key, shift) in [("z1", 0), ("z2", 3), ("z3", 5)] {
        let pairs: Vec<(f64, &str)> = members.iter().enumerate().map(|(n, member)| (scores[(n + shift) % 7], *member)).collect();
        assert_eq!(db.run(zadd(key, &pairs)).await, Response::Integer(7));
    }
    for _ in 0..3 {
        db.cmd("XADD x * f v").await;
    }
    assert_eq!(db.cmd("ZADD z5 -inf first inf last").await, Response::Integer(2));
    assert_eq!([db.cid("z1"), db.cid("z2"), db.cid("z3"), db.cid("x"), db.cid("z5")], [1, 2, 3, 4, 5]);

    // What each command sees is its own sorted set and nothing else.
    for (key, shift) in [("z1", 0), ("z2", 3), ("z3", 5)] {
        let mut expected: Vec<(f64, &str)> = members.iter().enumerate().map(|(n, member)| (scores[(n + shift) % 7], *member)).collect();
        expected.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.as_bytes().cmp(b.1.as_bytes())));
        let names: Vec<&str> = expected.iter().map(|(_, member)| *member).collect();
        assert_eq!(items(&db.run(zrange(key, 0, -1, false)).await), names, "{}", key);
        // From the back (the last record of the index part), one by one.
        for (back, name) in names.iter().rev().enumerate() {
            let at = -(back as i64) - 1;
            assert_eq!(items(&db.run(zrange(key, at, at, false)).await), [*name], "{} at {}", key, at);
            assert_eq!(items(&db.run(zrange(key, back as i64, back as i64, false)).await), [names[back]], "{} at {}", key, back);
        }
        assert_eq!(db.run(zcard(key)).await, Response::Integer(7));
        // The whole-value read walks the primary part.
        let whole: BTreeMap<String, f64> = expected.iter().map(|(score, member)| (member.to_string(), *score)).collect();
        match db.storage().get(key).await.unwrap() {
            Some(DataType::SortedSet(stored)) => {
                assert_eq!(stored.len(), 7, "{}", key);
                for (member, score) in &whole {
                    assert_eq!(stored[member].to_bits(), score.to_bits(), "{} {:?}", key, member);
                }
            }
            other => panic!("{:?}", other),
        }
    }
    assert_eq!(items(&db.cmd("ZRANGE z5 0 -1").await), ["first", "last"]);
    assert_eq!(items(&db.cmd("XRANGE x - +").await).len(), 9);
    db.check();

    // The records themselves, part by part.
    db.raw(|raw| {
        for cid in [1u64, 2, 3] {
            let primary = part_records(raw, cid, PART_MAIN);
            let index = part_records(raw, cid, PART_SCORE_INDEX);
            assert_eq!((primary.len(), index.len()), (7, 7), "collection {}", cid);
            // Every primary record is a member with an 8-byte score, and
            // the index part holds exactly the same pairs.
            let mut from_primary: Vec<Vec<u8>> = primary
                .iter()
                .map(|(member, value)| {
                    assert_eq!(value.len(), 8, "collection {}: a primary record's value is a score", cid);
                    assert!(members.iter().any(|known| known.as_bytes() == member.as_slice()), "{:02x?}", member);
                    [value.as_slice(), member.as_slice()].concat()
                })
                .collect();
            from_primary.sort();
            let from_index: Vec<Vec<u8>> = index
                .iter()
                .map(|(suffix, value)| {
                    assert!(value.is_empty(), "collection {}: an index record's value is empty", cid);
                    suffix.clone()
                })
                .collect();
            assert_eq!(from_index, from_primary, "collection {}", cid);
            // Seeks to the ends of a part stay inside it.
            let mut scan = PartScan::new(raw, cid, PART_MAIN);
            scan.seek(&[0xff; 12]);
            assert_eq!(scan.current().unwrap(), None, "collection {}: a seek past the last primary", cid);
            scan.seek_for_prev(&[0xff; 12]);
            assert_eq!(scan.current().unwrap().map(|(suffix, _)| suffix.to_vec()), Some(primary[6].0.clone()));
            let mut scan = PartScan::new(raw, cid, PART_SCORE_INDEX);
            scan.seek_for_prev(b"");
            assert_eq!(scan.current().unwrap(), None, "collection {}: nothing is before the first index record", cid);
            scan.seek(b"");
            assert_eq!(scan.current().unwrap().map(|(suffix, _)| suffix.to_vec()), Some(index[0].0.clone()));
            scan.seek_for_prev(&[0xff; 24]);
            assert_eq!(scan.current().unwrap().map(|(suffix, _)| suffix.to_vec()), Some(index[6].0.clone()));
            for part in [2u8, 0xff] {
                assert_eq!(part_records(raw, cid, part), Vec::new());
            }
        }
        assert_eq!(part_records(raw, 4, PART_MAIN).len(), 3);
        assert_eq!(part_records(raw, 4, PART_SCORE_INDEX), Vec::new());
    });

    // With one part emptied behind the engine's back, a read of the other
    // part does not wander into what is left around it.
    db.raw(|raw| {
        for (suffix, _) in part_records(raw, 2, PART_SCORE_INDEX) {
            raw.delete(keys::element_key(2, PART_SCORE_INDEX, &suffix)).unwrap();
        }
        assert_eq!(part_records(raw, 2, PART_SCORE_INDEX), Vec::new());
        assert_eq!(part_records(raw, 2, PART_MAIN).len(), 7);
        for (suffix, _) in part_records(raw, 3, PART_MAIN) {
            raw.delete(keys::element_key(3, PART_MAIN, &suffix)).unwrap();
        }
        assert_eq!(part_records(raw, 3, PART_MAIN), Vec::new());
        assert_eq!(part_records(raw, 3, PART_SCORE_INDEX).len(), 7);
    });
    // The index of z2 is gone: its range reads report that, from either
    // end, and return no primary record of z2 and no record of z1 or z3.
    for (start, stop) in [(0, -1), (0, 0), (-1, -1), (5, 6)] {
        let reply = db.run(zrange("z2", start, stop, true)).await;
        assert!(error_text(&reply).contains("fewer records than its header counts"), "{:?}", reply);
    }
    // The primaries of z3 are gone: its members have no scores, and the
    // whole-value read finds nothing, not the index records behind.
    assert_eq!(db.run(zscore("z3", "m")).await, Response::Null);
    assert_eq!(db.storage().get("z3").await.unwrap(), Some(DataType::SortedSet(BTreeMap::new())));
    assert_eq!(items(&db.cmd("ZRANGE z3 0 -1").await).len(), 7, "the index of z3 is still whole");
    assert_eq!(items(&db.cmd("ZRANGE z1 0 -1").await).len(), 7);
    let problems = db.report().problems;
    assert!(problems.iter().any(|problem| problem.contains("key \"z2\"") && problem.contains("has no index record")), "{:#?}", problems);
    assert!(problems.iter().any(|problem| problem.contains("key \"z3\"") && problem.contains("the header counts 7 members but 0 member records exist")), "{:#?}", problems);
}

// ---------------------------------------------------------------------------
// Streams against format 1
// ---------------------------------------------------------------------------

const MAX_ID: &str = "18446744073709551615-18446744073709551615";

fn stream_script() -> Vec<Request> {
    let key = |name: &str| name.to_string();
    let bounds: [(&str, &str); 26] = [
        ("-", "+"),
        ("+", "-"),
        ("-", "-"),
        ("+", "+"),
        ("0", "0"),
        ("5", "5"),
        ("5-1", "5-1"),
        ("5-2", "7"),
        ("5", "5-0"),
        ("6", "+"),
        ("-", "6"),
        ("7-1", "+"),
        ("-", "5-0"),
        ("1000", "1000"),
        ("1000-1", "2000"),
        ("0-1", "999"),
        ("007", "+7-01"),
        ("9", "5"),
        ("5-3", "5-2"),
        ("0-0", MAX_ID),
        ("18446744073709551615", "+"),
        ("18446744073709551615-18446744073709551614", "18446744073709551615"),
        ("18446744073709551616", "+"),
        ("-", "1-18446744073709551616"),
        ("(5", "+"),
        ("abc", "+"),
    ];
    let look = |script: &mut Vec<Request>| {
        for (start, end) in bounds {
            script.push(xrange("x", start, end, None));
        }
        for count in [0, 1, 2, 3, 1000] {
            script.push(xrange("x", "-", "+", Some(count)));
            script.push(xrange("x", "5-1", "+", Some(count)));
            script.push(xrange("x", "6", "1000", Some(count)));
        }
        script.push(xlen("x"));
        script.push(Request::Type { key: key("x") });
    };
    let mut script = vec![xrange("x", "-", "+", None), xrange("x", "abc", "+", None), xlen("x")];
    // Every entry has one field after repeats are folded, so that format
    // 1's reply, whose field order is not defined, can be compared exactly.
    let additions: [(&str, &[(&str, &str)]); 30] = [
        ("5-0", &[("f", "a")]),
        ("5-0", &[("f", "equal to the last")]),
        ("4-9", &[("f", "smaller")]),
        ("0-0", &[("f", "zero")]),
        ("0", &[("f", "zero")]),
        ("abc", &[("f", "invalid")]),
        ("5-", &[("f", "invalid")]),
        ("18446744073709551616-0", &[("f", "above u64")]),
        ("5-1", &[("f", "first"), ("f", "last value wins")]),
        ("5-*", &[("", "")]),
        ("005-0003", &[("f", "made canonical")]),
        ("6", &[("line\nbreak", " ")]),
        ("6-*", &[("f", "b")]),
        ("5-*", &[("f", "ms below the last")]),
        ("7-18446744073709551615", &[("f", "last sequence number")]),
        ("7-*", &[("f", "no sequence number left")]),
        ("*", &[("f", "the clock is behind: the next ID")]),
        ("8-*", &[("f", "c")]),
        ("*", &[("f", "d")]),
        ("1000-5", &[("f", "the clock's millisecond")]),
        ("*", &[("f", "e")]),
        ("*", &[("f", "g")]),
        ("1000-*", &[("f", "h")]),
        ("2000", &[("f", "i")]),
        ("1999-*", &[("f", "smaller")]),
        ("18446744073709551615-18446744073709551614", &[("f", "next to last ID")]),
        ("*", &[("f", "the last ID")]),
        ("*", &[("f", "exhausted")]),
        ("18446744073709551615-*", &[("f", "exhausted")]),
        (MAX_ID, &[("f", "exhausted")]),
    ];
    for (index, (id, fields)) in additions.iter().enumerate() {
        script.push(xadd("x", id, fields));
        script.push(xlen("x"));
        script.push(xrange("x", "-", "+", None));
        if index % 6 == 5 {
            look(&mut script);
        }
    }
    look(&mut script);
    // Other types.
    script.push(Request::Set { key: key("text"), value: key("v") });
    script.push(xadd("text", "*", &[("f", "v")]));
    script.push(xadd("text", "abc", &[("f", "v")]));
    script.push(xrange("text", "-", "+", None));
    script.push(xrange("text", "abc", "+", None));
    script.push(xlen("text"));
    script.push(Request::Get { key: key("x") });
    script.push(zcard("x"));
    script.push(Request::Exists { keys: vec![key("x"), key("text")] });
    // DEL forgets the last ID with the stream.
    script.push(del("x"));
    script.push(xlen("x"));
    script.push(xadd("x", "1-1", &[("f", "after DEL")]));
    script.push(xadd("x", "*", &[("f", "now")]));
    script.push(xadd("x", "*", &[("f", "now again")]));
    look(&mut script);
    // SET over the stream.
    script.push(Request::Set { key: key("x"), value: key("now a string") });
    script.push(xlen("x"));
    script.push(Request::Del { keys: vec![key("x"), key("text")] });
    script.push(Request::Exists { keys: vec![key("x"), key("text")] });
    script
}

#[tokio::test]
async fn every_stream_command_agrees_with_format_1_in_both_encodings() {
    agrees_with_format_1(&stream_script(), 1000).await;
}

#[tokio::test]
async fn the_fields_of_a_stream_entry_come_back_sorted_in_both_encodings() {
    for entries in [0, 100] {
        let db = Db::new(entries, DEFAULT_INLINE_MAX_BYTES);
        assert_eq!(db.run(xadd("x", "1-1", &[("b", "2"), ("", "0"), ("a", "1"), ("b", "3"), ("B", "4")])).await, text("1-1"));
        assert_eq!(db.run(xadd("x", "1-2", &[])).await, text("1-2"));
        assert_eq!(db.run(xadd("x", "2-0", &[("z", "z"), ("y", "y")])).await, text("2-0"));
        assert_eq!(db.is_per_element("x"), entries == 0);
        assert_eq!(
            items(&db.cmd("XRANGE x - +").await),
            ["1-1", "b", "2", "", "0", "a", "1", "b", "3", "B", "4", "1-2", "2-0", "z", "z", "y", "y"]
        );
        assert_eq!(items(&db.cmd("XRANGE x 1-2 2 COUNT 1").await), ["1-2"]);
        // The whole-value read gives the same entries.
        match db.storage().get("x").await.unwrap() {
            Some(DataType::Stream(stream)) => {
                assert_eq!(stream.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(), ["1-1", "1-2", "2-0"]);
                assert_eq!(stream[0].fields.len(), 5);
                assert_eq!(stream[0].fields[0], ("b".to_string(), "2".to_string()));
                assert_eq!(stream[0].fields[3], ("b".to_string(), "3".to_string()));
                assert!(stream[1].fields.is_empty());
                assert_eq!(stream[2].timestamp, UNIX_EPOCH + Duration::from_millis(2));
            }
            other => panic!("{:?}", other),
        }
    }
}

#[tokio::test]
async fn a_stream_is_inline_up_to_the_thresholds_and_per_element_above_them() {
    let mut db = Db::new(3, DEFAULT_INLINE_MAX_BYTES);
    db.clock.set(100);
    for seq in 0..3 {
        assert_eq!(db.cmd("XADD x * f v").await, text(&format!("100-{}", seq)));
    }
    assert!(!db.is_per_element("x"));
    // A refused XADD converts nothing.
    assert!(matches!(db.cmd("XADD x 99-0 f v").await, Response::Error(_)));
    assert!(!db.is_per_element("x"));
    assert_eq!(db.cmd("XADD x * f v").await, text("100-3"));
    assert_eq!(db.collection("x"), Some(PerElementBody::Stream(StreamBody { cid: 1, count: 4, last_ms: 100, last_seq: 3 })));
    assert_eq!(db.check().elements, 4);
    // The entries moved with their IDs and fields.
    assert_eq!(items(&db.cmd("XRANGE x - +").await), ["100-0", "f", "v", "100-1", "f", "v", "100-2", "f", "v", "100-3", "f", "v"]);
    // One XADD on a per-element stream writes one record and the header.
    let before = db.dump();
    assert_eq!(db.cmd("XADD x 200-7 g w").await, text("200-7"));
    let after = db.dump();
    assert_eq!(after.len(), before.len() + 1);
    let changed: Vec<&(Vec<u8>, Vec<u8>)> = after.iter().filter(|record| !before.contains(record)).collect();
    assert_eq!(
        changed,
        [
            &(keys::element_key(1, PART_MAIN, &stream_id_suffix(200, 7)), hex("01 01 67 01 77")),
            &(b"x".to_vec(), per_element_record(ValueType::Stream, None, &PerElementBody::Stream(StreamBody { cid: 1, count: 5, last_ms: 200, last_seq: 7 }))),
        ]
    );
    // A refused XADD writes nothing.
    for id in ["200-7", "200-6", "100", "0-0", "abc"] {
        assert!(matches!(db.cmd(&format!("XADD x {} f v", id)).await, Response::Error(_)), "{}", id);
    }
    assert_eq!(db.dump(), after);

    // By bytes: `71 00 01`, a 3-byte ID with its length, `01`, and the
    // field and value with their lengths. 64 bytes fit, 65 do not.
    for (value_len, per_element) in [(53, false), (54, true)] {
        let db = Db::new(100, 64);
        assert_eq!(db.run(xadd("x", "1-1", &[("f", "v".repeat(value_len).as_str())])).await, text("1-1"));
        assert_eq!(db.is_per_element("x"), per_element, "a value of {} bytes", value_len);
        assert_eq!(items(&db.cmd("XRANGE x - +").await)[2].len(), value_len);
    }
}

#[tokio::test]
async fn the_last_id_of_a_per_element_stream_is_kept_in_its_header() {
    let mut db = Db::new(1, DEFAULT_INLINE_MAX_BYTES);
    db.clock.set(1000);
    assert_eq!(db.cmd("XADD x 5-5 f v").await, text("5-5"));
    assert_eq!(db.cmd("XADD x 2000-18446744073709551614 f v").await, text("2000-18446744073709551614"));
    let cid = db.cid("x");
    let body = |count, last_ms, last_seq| Some(PerElementBody::Stream(StreamBody { cid, count, last_ms, last_seq }));
    assert_eq!(db.collection("x"), body(2, 2000, u64::MAX - 1));
    // The clock is behind the last ID: `*` continues from the header.
    assert_eq!(db.cmd("XADD x * f v").await, text("2000-18446744073709551615"));
    assert_eq!(db.collection("x"), body(3, 2000, u64::MAX));
    assert_eq!(error_text(&db.cmd("XADD x 2000-* f v").await), "ERR The ID specified in XADD is equal or smaller than the target stream top item");
    assert_eq!(db.cmd("XADD x * f v").await, text("2001-0"), "the sequence number rolls over into the millisecond");
    // It survives a reopen, and the clock moving past it.
    db.reopen();
    assert_eq!(db.collection("x"), body(4, 2001, 0));
    assert_eq!(db.cmd("XADD x 2001-* f v").await, text("2001-1"));
    db.clock.set(3000);
    assert_eq!(db.cmd("XADD x * f v").await, text("3000-0"));
    assert_eq!(error_text(&db.cmd("XADD x 2999-7 f v").await), "ERR The ID specified in XADD is equal or smaller than the target stream top item");
    // Up to the greatest ID, after which nothing can be added.
    assert_eq!(db.cmd(&format!("XADD x {} f v", MAX_ID)).await, text(MAX_ID));
    assert_eq!(db.collection("x"), body(7, u64::MAX, u64::MAX));
    for id in ["*", "18446744073709551615-*", MAX_ID, "5-5"] {
        assert_eq!(error_text(&db.cmd(&format!("XADD x {} f v", id)).await), "ERR The stream has exhausted the last possible ID, unable to add more items", "{}", id);
    }
    assert_eq!(db.cmd("XLEN x").await, Response::Integer(7));
    assert_eq!(items(&db.cmd(&format!("XRANGE x {} +", MAX_ID)).await), [MAX_ID, "f", "v"]);
    assert_eq!(items(&db.cmd("XRANGE x 18446744073709551615 +").await), [MAX_ID, "f", "v"]);
    db.check();

    // A header whose last ID is above every entry (what a stream will look
    // like once entries can be removed; no command does that today) is
    // consistent, and XADD continues from the header, not from the entries.
    let mut db = Db::new(1, DEFAULT_INLINE_MAX_BYTES);
    db.cmd("XADD y 5-0 f v").await;
    db.cmd("XADD y 6-0 f v").await;
    let cid = db.cid("y");
    db.raw(|raw| {
        let body = PerElementBody::Stream(StreamBody { cid, count: 2, last_ms: 900, last_seq: 9 });
        raw.put(b"y", per_element_record(ValueType::Stream, None, &body)).unwrap();
    });
    db.check();
    assert_eq!(error_text(&db.cmd("XADD y 900-9 f v").await), "ERR The ID specified in XADD is equal or smaller than the target stream top item");
    assert_eq!(db.cmd("XADD y 900-* f v").await, text("900-10"));
    assert_eq!(items(&db.cmd("XRANGE y 6 +").await), ["6-0", "f", "v", "900-10", "f", "v"]);
    db.check();
}

#[tokio::test]
async fn a_range_of_a_large_stream_is_what_format_1_returns() {
    let format1 = Db::format1();
    let db = Db::with_defaults();
    // 400 entries: three per millisecond for the even milliseconds.
    for side in [&format1, &db] {
        for n in 0..400u64 {
            let id = format!("{}-{}", 1000 + 2 * (n / 3), n % 3 * 5);
            assert_eq!(side.run(xadd("x", &id, &[("n", n.to_string().as_str())])).await, text(&id));
        }
    }
    assert_eq!(db.collection("x"), Some(PerElementBody::Stream(StreamBody { cid: 1, count: 400, last_ms: 1266, last_seq: 0 })));
    let bounds = ["-", "+", "0", "999", "1000", "1000-0", "1000-1", "1000-5", "1001", "1002-4", "1100", "1101-7", "1133-3", "1134", "1266", "1266-0", "1266-1", "1267", "5000"];
    let mut compared = 0;
    let mut longest = 0;
    for start in bounds {
        for end in bounds {
            for count in [None, Some(0), Some(1), Some(10), Some(400), Some(401)] {
                let request = xrange("x", start, end, count);
                let expected = format1.run(request.clone()).await;
                assert_eq!(db.run(request).await, expected, "XRANGE x {} {} COUNT {:?}", start, end, count);
                compared += 1;
                longest = longest.max(items(&expected).len());
            }
        }
    }
    assert_eq!((compared, longest), (19 * 19 * 6, 1200));
    // Ten entries from the middle.
    let middle = items(&db.cmd("XRANGE x 1134 + COUNT 10").await);
    assert_eq!(middle.len(), 30);
    assert_eq!((middle[0].as_str(), middle[2].as_str(), middle[27].as_str(), middle[29].as_str()), ("1134-0", "201", "1140-0", "210"));
    assert_eq!(db.cmd("XLEN x").await, Response::Integer(400));
    db.check();
}

// ---------------------------------------------------------------------------
// FREEFORM streams
// ---------------------------------------------------------------------------

fn entry(id: &str, fields: &[(&str, &str)]) -> StreamEntry {
    StreamEntry {
        id: id.to_string(),
        timestamp: UNIX_EPOCH,
        fields: fields.iter().map(|(field, value)| (field.to_string(), value.to_string())).collect(),
    }
}

#[tokio::test]
async fn a_freeform_stream_stays_inline_at_any_size() {
    // A stream as only older data has it: IDs that are any text, in any
    // order. Nothing may be kept inline here, and it still is.
    let legacy = vec![entry("7-0", &[("f", "seven")]), entry("abc", &[("f", "text")]), entry("5", &[("f", "five")]), entry("7-0", &[("f", "again")])];
    let format1 = Db::format1();
    let mut db = Db::new(0, 0);
    for side in [&format1, &db] {
        side.clock.set(3);
        side.storage().set("x", DataType::Stream(legacy.clone())).await.unwrap();
    }
    assert!(!db.is_per_element("x"));
    let mut script = vec![xlen("x"), xrange("x", "-", "+", None), xrange("x", "5", "+", None), xrange("x", "-", "+", Some(2))];
    // It grows far past any threshold.
    for n in 0..40 {
        script.push(xadd("x", if n % 4 == 0 { "*" } else { "7-*" }, &[("n", n.to_string().as_str())]));
        script.push(xadd("x", "7-0", &[("f", "too small")]));
    }
    script.extend([xlen("x"), xrange("x", "-", "+", None), xrange("x", "7-1", "7-30", Some(7)), xrange("x", "0", "6", None), xrange("x", "8", "+", None)]);
    for (index, request) in script.iter().enumerate() {
        let expected = format1.run(request.clone()).await;
        assert_eq!(db.run(request.clone()).await, expected, "step {}: {:?}", index, request);
        db.check();
    }
    assert_eq!(db.cmd("XLEN x").await, Response::Integer(44));
    assert!(!db.is_per_element("x"));
    assert_eq!(db.conversions(), 0);
    let record = db.raw(|raw| raw.get(b"x").unwrap().unwrap());
    assert_eq!(&record[..3], hex("71 02 2c"), "inline, FREEFORM, 44 entries");
    assert!(record.len() > 400);

    // The same number of entries with proper IDs is stored per element, by
    // XADD and by the whole-value write alike.
    let proper: Vec<StreamEntry> = (0..44).map(|n| entry(&format!("9-{}", n), &[("n", "v"), ("a", "b")])).collect();
    db.storage().set("proper", DataType::Stream(proper.clone())).await.unwrap();
    assert_eq!(db.collection("proper"), Some(PerElementBody::Stream(StreamBody { cid: 1, count: 44, last_ms: 9, last_seq: 43 })));
    match db.storage().get("proper").await.unwrap() {
        Some(DataType::Stream(stored)) => {
            assert_eq!(stored.len(), 44);
            for (stored, given) in stored.iter().zip(&proper) {
                assert_eq!((&stored.id, &stored.fields), (&given.id, &given.fields));
                assert_eq!(stored.timestamp, UNIX_EPOCH + Duration::from_millis(9));
            }
        }
        other => panic!("{:?}", other),
    }
    assert_eq!(db.cmd("XADD proper 9-* f v").await, text("9-44"));
    // An empty stream written whole is inline: there is no per-element
    // form of nothing.
    db.storage().set("empty", DataType::Stream(Vec::new())).await.unwrap();
    assert!(!db.is_per_element("empty"));
    assert_eq!(db.cmd("XLEN empty").await, Response::Integer(0));
    assert_eq!(db.cmd("XADD empty 1-1 f v").await, text("1-1"));
    assert!(db.is_per_element("empty"));
    // Writing a FREEFORM stream over a per-element one removes the latter.
    db.storage().set("proper", DataType::Stream(legacy)).await.unwrap();
    assert!(!db.is_per_element("proper"));
    assert_eq!(db.cmd("XLEN proper").await, Response::Integer(4));
    assert_eq!(db.check().per_element_collections, 1);
}

// ---------------------------------------------------------------------------
// Removal: DEL, SET, the Storage methods, expiry
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_storage_methods_read_write_and_remove_per_element_sorted_sets() {
    let db = Db::new(4, DEFAULT_INLINE_MAX_BYTES);
    let storage: Arc<dyn Storage> = db.storage().clone();
    let large: BTreeMap<String, f64> = (0..50).map(|n| (format!("m{:02}", n), f64::from(n % 5) - 2.0)).collect();
    storage.set("z", DataType::SortedSet(large.clone())).await.unwrap();
    assert_eq!(db.collection("z"), Some(PerElementBody::Counted(CountedBody { cid: 1, count: 50 })));
    assert_eq!(db.check().elements, 100);
    assert_eq!(storage.get("z").await.unwrap(), Some(DataType::SortedSet(large.clone())));
    assert_eq!(storage.get_type("z").await.unwrap(), Some("zset".to_string()));
    assert_eq!(db.cmd("ZSCORE z m07").await, text("0"));
    assert_eq!(items(&db.cmd("ZRANGE z 0 2 WITHSCORES").await), ["m00", "-2", "m05", "-2", "m10", "-2"]);
    assert_eq!(items(&db.cmd("ZRANGE z -2 -1").await), ["m44", "m49"]);
    // A NaN score has no encoding: refused, and the old value stays.
    let with_nan: BTreeMap<String, f64> = [("a".to_string(), 1.0), ("b".to_string(), f64::NAN)].into_iter().collect();
    assert!(storage.set("z", DataType::SortedSet(with_nan)).await.is_err());
    assert_eq!(db.cmd("ZCARD z").await, Response::Integer(50));
    // Replaced by a small one: the old collection goes, the new is inline.
    let small: BTreeMap<String, f64> = [("only".to_string(), -0.0)].into_iter().collect();
    storage.set("z", DataType::SortedSet(small)).await.unwrap();
    assert!(!db.is_per_element("z"));
    assert_eq!(items(&db.cmd("ZRANGE z 0 -1 WITHSCORES").await), ["only", "-0"]);
    assert_eq!(db.check().elements, 0);
    // DEL, SET and Storage::delete on per-element ones.
    for key in ["a", "b", "c"] {
        storage.set(key, DataType::SortedSet(large.clone())).await.unwrap();
    }
    assert_eq!(db.check().elements, 300);
    assert_eq!(db.cmd("DEL a").await, Response::Integer(1));
    assert_eq!(db.cmd("SET b text").await, Response::Ok);
    assert!(storage.delete("c").await.unwrap());
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (2, 0, 0));
    assert_eq!(db.storage().format2_counters().unwrap().teardowns, 4);
}

#[tokio::test]
async fn an_expired_per_element_sorted_set_or_stream_is_absent_and_the_next_write_removes_it() {
    let mut db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    db.clock.set(10);
    assert_eq!(db.cmd("ZADD z 1 a 2 b 3 c").await, Response::Integer(3));
    for _ in 0..3 {
        db.cmd("XADD x * f v").await;
    }
    let (zset_cid, stream_cid) = (db.cid("z"), db.cid("x"));
    // No command sets an expiry time yet: put one into the headers.
    db.raw(|raw| {
        let body = PerElementBody::Counted(CountedBody { cid: zset_cid, count: 3 });
        raw.put(b"z", per_element_record(ValueType::ZSet, Some(1000), &body)).unwrap();
        let body = PerElementBody::Stream(StreamBody { cid: stream_cid, count: 3, last_ms: 10, last_seq: 2 });
        raw.put(b"x", per_element_record(ValueType::Stream, Some(1000), &body)).unwrap();
    });
    db.clock.set(999);
    assert_eq!(items(&db.cmd("ZRANGE z 0 -1").await), ["a", "b", "c"]);
    assert_eq!(db.cmd("XLEN x").await, Response::Integer(3));
    // Writes to a live collection keep the expiry time.
    assert_eq!(db.cmd("ZADD z 0 d 9 a").await, Response::Integer(1));
    assert_eq!(db.cmd("ZREM z d").await, Response::Integer(1));
    assert_eq!(db.cmd("XADD x * f v").await, text("999-0"));
    let headers = db.raw(|raw| (raw.get(b"z").unwrap().unwrap(), raw.get(b"x").unwrap().unwrap()));
    assert_eq!(headers.0, per_element_record(ValueType::ZSet, Some(1000), &PerElementBody::Counted(CountedBody { cid: zset_cid, count: 3 })));
    assert_eq!(
        headers.1,
        per_element_record(ValueType::Stream, Some(1000), &PerElementBody::Stream(StreamBody { cid: stream_cid, count: 4, last_ms: 999, last_seq: 0 }))
    );
    db.check();

    db.clock.set(1000);
    for line in ["ZRANGE z 0 -1 WITHSCORES", "XRANGE x - +"] {
        assert_eq!(db.cmd(line).await, Response::Array(Vec::new()), "{}", line);
    }
    for line in ["ZCARD z", "XLEN x", "EXISTS z x"] {
        assert_eq!(db.cmd(line).await, Response::Integer(0), "{}", line);
    }
    assert_eq!(db.cmd("ZSCORE z a").await, Response::Null);
    assert_eq!(db.check().elements, 10, "reads remove nothing");
    // A removal that finds nothing still removes the expired records; a
    // new stream starts from no last ID and has no expiry time.
    assert_eq!(db.cmd("ZREM z a").await, Response::Integer(0));
    assert_eq!(db.cmd("XADD x 1-1 f new").await, text("1-1"));
    assert_eq!(db.storage().format2_counters().unwrap().teardowns, 2);
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (1, 0, 0));
    db.clock.set(u64::MAX);
    assert_eq!(items(&db.cmd("XRANGE x - +").await), ["1-1", "f", "new"]);
    // And the other way round: a sorted set where the expired stream was.
    let mut db = Db::new(0, 0);
    db.cmd("XADD k 5-5 f v").await;
    let cid = db.cid("k");
    db.raw(|raw| {
        let body = PerElementBody::Stream(StreamBody { cid, count: 1, last_ms: 5, last_seq: 5 });
        raw.put(b"k", per_element_record(ValueType::Stream, Some(1000), &body)).unwrap();
    });
    db.clock.set(2000);
    assert_eq!(db.cmd("ZADD k 1 a").await, Response::Integer(1));
    assert_eq!(db.collection("k"), Some(PerElementBody::Counted(CountedBody { cid: db.cid("k"), count: 1 })));
    assert!(db.cid("k") > cid);
    assert_eq!(db.check().elements, 2);
}

// ---------------------------------------------------------------------------
// The checker, and commands on damaged records
// ---------------------------------------------------------------------------

/// A sorted set `z` (collection 1: a 1, b 2, c 2) and a stream `x`
/// (collection 2: 5-0, 5-1, 7-0), both per element.
async fn db_with_a_sorted_set_and_a_stream() -> Db {
    let db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    assert_eq!(db.cmd("ZADD z 1 a 2 b 2 c").await, Response::Integer(3));
    for id in ["5-0", "5-1", "7-0"] {
        assert_eq!(db.cmd(&format!("XADD x {} f v", id)).await, text(id));
    }
    assert_eq!((db.cid("z"), db.cid("x")), (1, 2));
    db
}

type Damage = Box<dyn Fn(&rocksdb::DB)>;

fn put(key: Vec<u8>, value: Vec<u8>) -> Damage {
    Box::new(move |raw| raw.put(&key, &value).unwrap())
}

fn delete(key: Vec<u8>) -> Damage {
    Box::new(move |raw| raw.delete(&key).unwrap())
}

/// A NaN in the sortable form of a score.
const NAN_SCORE8: [u8; 8] = [0xff, 0xf8, 0, 0, 0, 0, 0, 0];

#[tokio::test]
async fn the_checker_reports_each_kind_of_damage_to_a_sorted_set_or_stream() {
    let mut db = db_with_a_sorted_set_and_a_stream().await;
    db.close();
    let raw = raw_open(&db.path);
    let original = dump_of(&raw);
    let clean = check::verify(&raw).unwrap();
    assert!(clean.is_clean(), "{:?}", clean.problems);
    assert_eq!((clean.headers, clean.per_element_collections, clean.elements, clean.directory_records), (2, 2, 9, 2));

    let zset_header = |count| per_element_record(ValueType::ZSet, None, &PerElementBody::Counted(CountedBody { cid: 1, count }));
    let stream_header = |count, last_ms, last_seq| {
        per_element_record(ValueType::Stream, None, &PerElementBody::Stream(StreamBody { cid: 2, count, last_ms, last_seq }))
    };
    let primary = |member: &[u8]| keys::element_key(1, PART_MAIN, member);
    let index = |score: f64, member: &[u8]| keys::element_key(1, PART_SCORE_INDEX, &index_suffix(score, member));
    let entry_key = |ms, seq| keys::element_key(2, PART_MAIN, &stream_id_suffix(ms, seq));
    let score8 = |score: f64| index_suffix(score, b"");
    let fields = hex("01 01 66 01 76");
    let cases: Vec<(&str, Vec<Damage>, &[&str])> = vec![
        // Sorted set: the two parts are in one-to-one correspondence.
        ("a lost index record", vec![delete(index(2.0, b"b"))], &["key \"z\" (collection 1): member [62] has no index record with its score"]),
        (
            "a lost primary record",
            vec![delete(primary(b"b"))],
            &["the header counts 3 members but 2 member records exist", "names member [62], which has no record of its own"],
        ),
        (
            "an index record left at the old score",
            vec![put(index(7.0, b"a"), Vec::new())],
            &["member [61] has an index record with the score c01c000000000000 but its own record holds bff0000000000000"],
        ),
        (
            "an index record that was not moved",
            vec![put(primary(b"a"), score8(7.0))],
            &["member [61] has an index record with the score bff0000000000000 but its own record holds c01c000000000000", "member [61] has no index record with its score"],
        ),
        ("an index record of no member", vec![put(index(1.0, b"ghost"), Vec::new())], &["names member [67, 68, 6f, 73, 74], which has no record of its own"]),
        (
            "an index record with a value",
            vec![put(index(2.0, b"b"), b"x".to_vec())],
            &["has a value of 1 bytes; an index record's value is empty"],
        ),
        ("a member with no records in the count", vec![put(b"z".to_vec(), zset_header(4))], &["the header counts 4 members but 3 member records exist"]),
        (
            "an extra member, both records",
            vec![put(primary(b"d"), score8(0.5)), put(index(0.5, b"d"), Vec::new())],
            &["the header counts 3 members but 4 member records exist"],
        ),
        (
            "a NaN in an index key",
            vec![put(keys::element_key(1, PART_SCORE_INDEX, &[&NAN_SCORE8[..], b"a"].concat()), Vec::new())],
            &["a sorted-set score is not a number"],
        ),
        ("a NaN in a primary record", vec![put(primary(b"a"), NAN_SCORE8.to_vec())], &["member [61]: a sorted-set score is not a number"]),
        ("a primary value that is not a score", vec![put(primary(b"a"), b"1.0".to_vec())], &["member [61]: a sorted-set member's value is not an 8-byte score"]),
        ("an index key shorter than a score", vec![put(keys::element_key(1, PART_SCORE_INDEX, b"abc"), Vec::new())], &["a sorted-set index key is shorter than a score"]),
        ("a sorted-set record in another part", vec![put(keys::element_key(1, 2, b"a"), Vec::new())], &["a record in part 0x02, which a sorted set does not have"]),
        // Stream.
        ("a lost entry", vec![delete(entry_key(5, 1))], &["key \"x\" (collection 2): the header counts 3 entries but 2 entry records exist"]),
        ("a count that is too low", vec![put(b"x".to_vec(), stream_header(2, 7, 0))], &["the header counts 2 entries but 3 entry records exist"]),
        (
            "an entry above the header's last ID",
            vec![put(entry_key(7, 1), fields.clone()), put(b"x".to_vec(), stream_header(4, 7, 0))],
            &["the header's last ID is 7-0 but the stream holds the greater ID 7-1"],
        ),
        ("a last ID that was not updated", vec![put(b"x".to_vec(), stream_header(3, 5, 1))], &["the header's last ID is 5-1 but the stream holds the greater ID 7-0"]),
        (
            "an entry key that is too short",
            vec![put(keys::element_key(2, PART_MAIN, &stream_id_suffix(6, 0)[..15]), fields.clone())],
            &["a stream entry's key is not a 16-byte ID", "the header counts 3 entries but 4 entry records exist"],
        ),
        (
            "an entry key that is too long",
            vec![put(keys::element_key(2, PART_MAIN, &[stream_id_suffix(5, 0), vec![0]].concat()), fields.clone())],
            &["a stream entry's key is not a 16-byte ID"],
        ),
        ("fields that do not decode", vec![put(entry_key(5, 1), hex("02 01 66 01 76"))], &["the fields of entry", "do not decode"]),
        ("an entry with no value at all", vec![put(entry_key(5, 1), Vec::new())], &["do not decode"]),
        ("a stream record in another part", vec![put(keys::element_key(2, PART_SCORE_INDEX, &stream_id_suffix(5, 0)), fields.clone())], &["a record in part 0x01, which a stream does not have"]),
        // Headers of one type over the records of the other.
        ("a stream header over a sorted set", vec![put(b"z".to_vec(), per_element_record(ValueType::Stream, None, &PerElementBody::Stream(StreamBody { cid: 1, count: 3, last_ms: 1, last_seq: 1 })))], &["a stream entry's key is not a 16-byte ID", "which a stream does not have"]),
        ("a sorted-set header over a stream", vec![put(b"x".to_vec(), per_element_record(ValueType::ZSet, None, &PerElementBody::Counted(CountedBody { cid: 2, count: 3 })))], &["a sorted-set member's value is not an 8-byte score"]),
    ];
    for (name, damage, expected) in &cases {
        for step in damage {
            step(&raw);
        }
        let report = check::verify(&raw).unwrap();
        for expected in *expected {
            assert!(report.problems.iter().any(|problem| problem.contains(expected)), "{}: expected {:?} among {:#?}", name, expected, report.problems);
        }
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
    // A last ID above the greatest entry is not damage.
    raw.put(b"x", stream_header(3, 7, 1)).unwrap();
    raw.put(b"x", stream_header(3, u64::MAX, u64::MAX)).unwrap();
    assert!(check::verify(&raw).unwrap().is_clean());
}

#[tokio::test]
async fn commands_on_damaged_element_records_reply_with_an_error_and_never_panic() {
    let mut db = db_with_a_sorted_set_and_a_stream().await;
    let corrupt = |reply: Response| {
        let message = error_text(&reply).to_string();
        assert!(message.contains(CORRUPT) && (message.contains("\"z\"") || message.contains("\"x\"")), "{}", message);
        message
    };

    // A NaN in an index key: the range that reaches it is refused, with or
    // without scores; one that does not reach it is answered.
    db.raw(|raw| raw.put(keys::element_key(1, PART_SCORE_INDEX, &[&NAN_SCORE8[..], b"n"].concat()), b"").unwrap());
    assert_eq!(items(&db.cmd("ZRANGE z 0 1").await), ["a", "b"]);
    db.raw(|raw| raw.put(b"z", per_element_record(ValueType::ZSet, None, &PerElementBody::Counted(CountedBody { cid: 1, count: 4 }))).unwrap());
    for line in ["ZRANGE z 0 -1", "ZRANGE z 0 -1 WITHSCORES", "ZRANGE z -1 -1", "ZRANGE z 3 3"] {
        assert!(corrupt(db.cmd(line).await).contains("a sorted-set score is not a number"), "{}", line);
    }
    assert_eq!(items(&db.cmd("ZRANGE z 0 2").await), ["a", "b", "c"]);
    // An index key too short to hold a score.
    db.raw(|raw| {
        raw.delete(keys::element_key(1, PART_SCORE_INDEX, &[&NAN_SCORE8[..], b"n"].concat())).unwrap();
        raw.put(keys::element_key(1, PART_SCORE_INDEX, b"\xff\xff"), b"").unwrap();
    });
    assert!(corrupt(db.cmd("ZRANGE z -1 -1").await).contains("shorter than a score"));
    // A member that is not text.
    db.raw(|raw| {
        raw.delete(keys::element_key(1, PART_SCORE_INDEX, b"\xff\xff")).unwrap();
        raw.put(keys::element_key(1, PART_SCORE_INDEX, &index_suffix(9.0, b"\xff\xfe")), b"").unwrap();
    });
    corrupt(db.cmd("ZRANGE z 0 -1").await);
    // Primary records that hold no score: ZSCORE, ZADD and ZREM of that
    // member are refused and write nothing; other members work.
    for value in [&b""[..], b"1", b"123456789", &NAN_SCORE8] {
        db.raw(|raw| raw.put(keys::element_key(1, PART_MAIN, b"a"), value).unwrap());
        let before = db.dump();
        for line in ["ZSCORE z a", "ZADD z 5 a", "ZADD z 5 new 6 a", "ZREM z a", "ZREM z b a"] {
            corrupt(db.cmd(line).await);
        }
        assert!(db.storage().get("z").await.is_err());
        assert_eq!(db.dump(), before);
        assert_eq!(db.cmd("ZSCORE z b").await, text("2"));
    }
    // A count far above what is there: no allocation by it, an error
    // where the records run out.
    db.raw(|raw| {
        raw.delete(keys::element_key(1, PART_SCORE_INDEX, &index_suffix(9.0, b"\xff\xfe"))).unwrap();
        raw.put(keys::element_key(1, PART_MAIN, b"a"), index_suffix(1.0, b"")).unwrap();
        raw.put(b"z", per_element_record(ValueType::ZSet, None, &PerElementBody::Counted(CountedBody { cid: 1, count: 1 << 40 }))).unwrap();
    });
    for line in ["ZRANGE z 0 -1", "ZRANGE z 0 -1 WITHSCORES", "ZRANGE z 5 9"] {
        corrupt(db.cmd(line).await);
    }
    assert_eq!(items(&db.cmd("ZRANGE z 0 1").await), ["a", "b"]);
    assert_eq!(db.cmd("ZSCORE z c").await, text("2"));

    // Stream entries: a key that is no ID, and values that are no fields.
    db.raw(|raw| raw.put(keys::element_key(2, PART_MAIN, &stream_id_suffix(6, 0)[..9]), hex("00")).unwrap());
    assert!(corrupt(db.cmd("XRANGE x - +").await).contains("a stream entry's key is not a 16-byte ID"));
    assert_eq!(items(&db.cmd("XRANGE x - + COUNT 2").await), ["5-0", "f", "v", "5-1", "f", "v"], "entries before the damage are still read");
    assert_eq!(items(&db.cmd("XRANGE x 7 +").await), ["7-0", "f", "v"]);
    assert!(db.storage().get("x").await.is_err());
    db.raw(|raw| raw.delete(keys::element_key(2, PART_MAIN, &stream_id_suffix(6, 0)[..9])).unwrap());
    for value in [hex(""), hex("01"), hex("05 01 66 01 76"), hex("01 01 66 01 76 00"), hex("01 01 ff 01 76"), hex("ff ff ff ff ff ff ff ff ff 7f")] {
        db.raw(|raw| raw.put(keys::element_key(2, PART_MAIN, &stream_id_suffix(5, 1)), &value).unwrap());
        corrupt(db.cmd("XRANGE x - +").await);
        corrupt(db.cmd("XRANGE x 5-1 5-1").await);
        assert_eq!(items(&db.cmd("XRANGE x 6 +").await), ["7-0", "f", "v"]);
        assert!(db.storage().get("x").await.is_err());
    }
    // A field twice, and fields in descending order, are what was written.
    db.raw(|raw| raw.put(keys::element_key(2, PART_MAIN, &stream_id_suffix(5, 1)), hex("03 01 67 00 01 66 00 01 67 01 31")).unwrap());
    assert_eq!(items(&db.cmd("XRANGE x 5-1 5-1").await), ["5-1", "g", "", "f", "", "g", "1"]);
    assert!(db.storage().get("x").await.is_ok());
    // The header alone answers XLEN and XADD.
    assert_eq!(db.cmd("XLEN x").await, Response::Integer(3));
    assert_eq!(db.cmd("XADD x 7-* f v").await, text("7-1"));
    // Whatever is there can still be removed.
    assert_eq!(db.cmd("DEL z x").await, Response::Integer(2));
    let report = db.check();
    assert_eq!((report.headers, report.elements), (0, 0));
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    fn bytes(&mut self, max_len: u64) -> Vec<u8> {
        (0..self.below(max_len + 1)).map(|_| self.next() as u8).collect()
    }
}

/// Arbitrary bytes as element records and header bodies of sorted sets and
/// streams: every command replies (with a value or an error) and the
/// checker reports, and nothing panics.
#[tokio::test]
async fn sorted_set_and_stream_commands_survive_arbitrary_element_records() {
    let mut rng = SplitMix64(0x5EED_2C);
    let mut db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    let (mut errors, mut answers, mut problems) = (0, 0, 0);
    for round in 0..40 {
        db.close();
        {
            let raw = raw_open(&db.path);
            for (key, _) in dump_of(&raw) {
                if key.as_slice() != diskdb::storage::format::FORMAT_MARKER_KEY {
                    raw.delete(key).unwrap();
                }
            }
            raw.put(keys::NEXT_CID_KEY, encode_next_cid(100)).unwrap();
            for cid in 1..=4u64 {
                let (name, value_type) = if cid % 2 == 1 { (format!("z{}", cid), ValueType::ZSet) } else { (format!("x{}", cid), ValueType::Stream) };
                // A header that is right, or whose numbers are anything.
                let count = if rng.below(3) == 0 { rng.next() >> rng.below(64) } else { 1 + rng.below(8) };
                let body = match value_type {
                    ValueType::ZSet => PerElementBody::Counted(CountedBody { cid, count: count.max(1) }),
                    _ => PerElementBody::Stream(StreamBody { cid, count: count.max(1), last_ms: rng.below(4), last_seq: rng.next() >> rng.below(64) }),
                };
                let mut header = per_element_record(value_type, None, &body);
                if rng.below(6) == 0 {
                    let at = rng.below(header.len() as u64) as usize;
                    header[at] = rng.next() as u8;
                }
                raw.put(name.as_bytes(), header).unwrap();
                raw.put(keys::directory_key(name.as_bytes()), cid.to_be_bytes()).unwrap();
                for _ in 0..rng.below(12) {
                    let part = [0u8, 0, 0, 1, 1, 2][rng.below(6) as usize];
                    // Suffixes and values of the right shape, of nearly the
                    // right shape, and of no shape.
                    let suffix = match rng.below(5) {
                        0 => rng.bytes(20),
                        1 => stream_id_suffix(rng.below(4), rng.below(4)),
                        2 => index_suffix([0.0, -0.0, 1.5, f64::INFINITY][rng.below(4) as usize], &rng.bytes(3)),
                        3 => [&NAN_SCORE8[..], &rng.bytes(3)].concat(),
                        _ => vec![b'a' + rng.below(4) as u8],
                    };
                    let value = match rng.below(5) {
                        0 => rng.bytes(12),
                        1 => Vec::new(),
                        2 => index_suffix([0.0, -1.0, f64::MAX][rng.below(3) as usize], b""),
                        3 => hex("01 01 66 01 76"),
                        _ => NAN_SCORE8.to_vec(),
                    };
                    raw.put(keys::element_key(cid, part, &suffix), value).unwrap();
                }
            }
        }
        db.reopen();
        problems += db.report().problems.len();
        for name in ["z1", "x2", "z3", "x4"] {
            let k = || name.to_string();
            let requests = vec![
                zcard(name),
                zrange(name, 0, -1, true),
                zrange(name, -3, -1, false),
                zrange(name, 2, 4, true),
                zscore(name, "a"),
                zscore(name, "b"),
                xlen(name),
                xrange(name, "-", "+", None),
                xrange(name, "1", "3", Some(2)),
                xrange(name, "2-1", "+", Some(1)),
                zadd(name, &[(1.0, "a"), (2.0, "fresh")]),
                zrem(name, &["a", "b", "c"]),
                zrange(name, 0, -1, true),
                xadd(name, "*", &[("f", "v")]),
                xadd(name, "3-*", &[("f", "v")]),
                xrange(name, "-", "+", None),
                Request::Type { key: k() },
            ];
            for request in requests {
                match db.run(request).await {
                    Response::Error(_) => errors += 1,
                    _ => answers += 1,
                }
            }
            let _ = db.storage().get(name).await;
            problems += db.report().problems.len();
            if round % 2 == 0 {
                // A header that does not decode cannot be removed.
                let _ = db.run(del(name)).await;
            }
        }
    }
    assert!(errors > 300, "only {} error replies; the records are too tame", errors);
    assert!(answers > 300, "only {} replies that are not errors; the records are too wild", answers);
    assert!(problems > 300, "the checker reported only {} problems", problems);
}

// ---------------------------------------------------------------------------
// Readers beside a writer
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readers_of_a_sorted_set_or_stream_never_see_half_of_a_write() {
    let db = Arc::new(Db::with_defaults());
    // 200 fixed members, and 40 that one command adds and one removes.
    let fixed: Vec<(f64, String)> = (0..200).map(|n| (f64::from(n), format!("fixed-{:03}", n))).collect();
    assert_eq!(db.run(Request::ZAdd { key: "z".to_string(), members: fixed }).await, Response::Integer(200));
    assert_eq!(db.cmd("ZADD z 1000 last").await, Response::Integer(1));
    for n in 0..200 {
        db.run(xadd("x", &format!("{}-0", n + 1), &[("f", "v")])).await;
    }
    assert!(db.is_per_element("z") && db.is_per_element("x"));

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (db, stop) = (db.clone(), stop.clone());
        tokio::spawn(async move {
            let extras: Vec<(f64, String)> = (0..40).map(|n| (f64::from(n) + 0.5, format!("extra-{:02}", n))).collect();
            let names: Vec<String> = extras.iter().map(|(_, name)| name.clone()).collect();
            let mut rounds = 0u64;
            while !stop.load(Ordering::Relaxed) {
                assert_eq!(db.run(Request::ZAdd { key: "z".to_string(), members: extras.clone() }).await, Response::Integer(40));
                // Every score of the extras moves in one command.
                let moved: Vec<(f64, String)> = extras.iter().map(|(score, name)| (score + 500.0, name.clone())).collect();
                assert_eq!(db.run(Request::ZAdd { key: "z".to_string(), members: moved }).await, Response::Integer(0));
                assert_eq!(db.run(Request::ZRem { key: "z".to_string(), members: names.clone() }).await, Response::Integer(40));
                db.run(xadd("x", "*", &[("f", "v")])).await;
                rounds += 1;
            }
            rounds
        })
    };
    let mut readers = Vec::new();
    for _ in 0..3 {
        let (db, stop) = (db.clone(), stop.clone());
        readers.push(tokio::spawn(async move {
            let mut reads = 0u64;
            while !stop.load(Ordering::Relaxed) {
                // The window is placed with the count: the last member is
                // the same before, between and after the writer's commands.
                assert_eq!(items(&db.cmd("ZRANGE z -1 -1").await), ["last"]);
                let all = items(&db.cmd("ZRANGE z 0 -1 WITHSCORES").await);
                assert!(all.len() == 402 || all.len() == 482, "{} strings", all.len());
                let extras: Vec<f64> = all.chunks(2).filter(|pair| pair[0].starts_with("extra-")).map(|pair| pair[1].parse().unwrap()).collect();
                assert!(extras.is_empty() || extras.len() == 40);
                assert!(extras.iter().all(|score| *score < 100.0) || extras.iter().all(|score| *score > 100.0), "scores of two moments: {:?}", extras);
                let tail = items(&db.cmd("ZRANGE z -45 -1").await);
                assert_eq!(tail.len(), 45);
                assert_eq!(tail[44], "last");
                let card = db.cmd("ZCARD z").await;
                assert!(card == Response::Integer(201) || card == Response::Integer(241), "{:?}", card);
                // A stream only grows, and a range is a run of whole entries.
                let entries = items(&db.cmd("XRANGE x 150 + COUNT 80").await);
                assert!(entries.len() >= 51 * 3 && entries.len().is_multiple_of(3), "{}", entries.len());
                assert_eq!(entries[0], "150-0");
                reads += 1;
            }
            reads
        }));
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    stop.store(true, Ordering::Relaxed);
    let rounds = writer.await.unwrap();
    for reader in readers {
        assert!(reader.await.unwrap() > 0);
    }
    assert!(rounds > 0);
    db.check();
    assert_eq!(db.cmd("ZCARD z").await, Response::Integer(201));
    assert_eq!(db.cmd("XLEN x").await, Response::Integer(200 + rounds as i64));
}

#[tokio::test]
async fn a_large_sorted_set_and_stream_are_read_and_changed_one_element_at_a_time() {
    let mut db = Db::with_defaults();
    db.clock.set(1);
    let members: Vec<(f64, String)> = (0..20_000).map(|n| (f64::from(n % 1000), format!("member-{:05}", n))).collect();
    assert_eq!(db.run(Request::ZAdd { key: "z".to_string(), members }).await, Response::Integer(20_000));
    let entries: Vec<StreamEntry> = (0..20_000).map(|n| entry(&format!("{}-0", n + 1), &[("n", "v")])).collect();
    db.storage().set("x", DataType::Stream(entries)).await.unwrap();
    assert_eq!(db.check().elements, 60_000);
    let before: HashMap<Vec<u8>, Vec<u8>> = db.dump().into_iter().collect();

    assert_eq!(db.cmd("ZADD z 5 member-00005").await, Response::Integer(0), "an unchanged score");
    assert_eq!(db.cmd("ZADD z 0.5 member-19999 7 new").await, Response::Integer(1));
    assert_eq!(db.cmd("ZREM z member-00000").await, Response::Integer(1));
    assert_eq!(db.cmd("XADD x * f v").await, text("20000-1"));
    assert_eq!(db.cmd("ZCARD z").await, Response::Integer(20_000));
    assert_eq!(db.cmd("ZSCORE z member-19999").await, text("0.5"));
    assert_eq!(items(&db.cmd("ZRANGE z 0 2 WITHSCORES").await), ["member-01000", "0", "member-02000", "0", "member-03000", "0"]);
    assert_eq!(items(&db.cmd("ZRANGE z 19 20").await), ["member-19999", "member-00001"]);
    assert_eq!(items(&db.cmd("ZRANGE z -1 -1 WITHSCORES").await), ["member-18999", "999"]);
    assert_eq!(items(&db.cmd("XRANGE x 10000 + COUNT 2").await), ["10000-0", "n", "v", "10001-0", "n", "v"]);
    assert_eq!(db.cmd("XLEN x").await, Response::Integer(20_001));

    // Exactly the records of the elements that changed were written.
    let after: HashMap<Vec<u8>, Vec<u8>> = db.dump().into_iter().collect();
    let mut changed: Vec<&Vec<u8>> = after.iter().filter(|(key, value)| before.get(*key) != Some(*value)).map(|(key, _)| key).collect();
    changed.extend(before.keys().filter(|key| !after.contains_key(*key)));
    changed.sort();
    let mut expected = vec![
        // member-19999: its primary, its old and its new index record.
        keys::element_key(1, PART_MAIN, b"member-19999"),
        keys::element_key(1, PART_SCORE_INDEX, &index_suffix(999.0, b"member-19999")),
        keys::element_key(1, PART_SCORE_INDEX, &index_suffix(0.5, b"member-19999")),
        // new: both records. member-00000: both records.
        keys::element_key(1, PART_MAIN, b"new"),
        keys::element_key(1, PART_SCORE_INDEX, &index_suffix(7.0, b"new")),
        keys::element_key(1, PART_MAIN, b"member-00000"),
        keys::element_key(1, PART_SCORE_INDEX, &index_suffix(0.0, b"member-00000")),
        // The stream: one entry and its header. The sorted set's header is
        // unchanged: one member came and one went, in two commands, so it
        // was written twice and holds the count it held.
        keys::element_key(2, PART_MAIN, &stream_id_suffix(20_000, 1)),
        b"x".to_vec(),
    ];
    expected.sort();
    assert_eq!(changed, expected.iter().collect::<Vec<_>>());
    db.check();
}

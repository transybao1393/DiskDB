//! Lists of storage format 2 in the per-element encoding: one record per
//! item, keyed by a 64-bit position, with the positions of the first and
//! one past the last item in the header.
//!
//! What is here:
//!
//! - golden bytes of specification section 23.4, written by the commands;
//! - every list command in both encodings, against format 1 and against a
//!   model, with every index a client can send;
//! - the thresholds, exactly, and the rule that a list never goes back to
//!   the inline encoding;
//! - `LLEN` from the header alone, `LRANGE` reading only its window;
//! - the ends of the position space, and lists whose records lie right
//!   against those of the next collection or part;
//! - the consistency checker for lists, one violation at a time;
//! - removal by DEL, SET, the `Storage` methods and expiry;
//! - readers beside writers: a window is never short or shifted;
//! - arbitrary bytes where headers and item records should be.

use diskdb::clock::ManualClock;
use diskdb::commands::CommandExecutor;
use diskdb::config::SyncMode;
use diskdb::data_types::DataType;
use diskdb::protocol::{Request, Response};
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::v2::check::{self, CheckReport};
use diskdb::storage::v2::cid::encode_next_cid;
use diskdb::storage::v2::header::{per_element_record, ListBody, PerElementBody, ValueType};
use diskdb::storage::v2::keys;
use diskdb::storage::v2::{DEFAULT_INLINE_MAX_BYTES, DEFAULT_INLINE_MAX_ENTRIES};
use diskdb::storage::Storage;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";
const EXHAUSTED: &str = "List position space exhausted";
const CORRUPT: &str = "Corrupt or unsupported record";
/// The position of the first item of a list when it is converted.
const MIDDLE: u64 = 1 << 63;

type Records = Vec<(Vec<u8>, Vec<u8>)>;

/// Bytes from hex text; spaces are ignored.
fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    assert!(digits.len() % 2 == 0, "odd number of hex digits in {:?}", text);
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

    /// Every stored record. The database is closed and opened again.
    fn dump(&mut self) -> Records {
        self.raw(dump_of)
    }

    /// The consistency checker's report, problems and all.
    fn report(&self) -> CheckReport {
        self.storage().check().unwrap().expect("a format-2 database has a checker")
    }

    /// Run the consistency checker and insist that it finds nothing.
    fn check(&self) -> CheckReport {
        let report = self.report();
        assert!(report.is_clean(), "{:#?}", report.problems);
        report
    }

    /// The per-element list stored at `key`, from the checker's report.
    fn list(&self, key: &str) -> Option<ListBody> {
        self.report().collections.iter().find(|collection| collection.key == key.as_bytes()).map(|collection| {
            match collection.body {
                PerElementBody::List(body) => body,
                other => panic!("{:?} is stored per element but not as a list: {:?}", key, other),
            }
        })
    }

    fn is_per_element(&self, key: &str) -> bool {
        self.list(key).is_some()
    }

    fn counters(&self) -> (u64, u64, u64) {
        let counters = self.storage().format2_counters().unwrap();
        (counters.conversions, counters.emptied, counters.teardowns)
    }
}

fn text(value: &str) -> Response {
    Response::String(Some(value.to_string()))
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn lpush(key: &str, values: &[&str]) -> Request {
    Request::LPush { key: key.to_string(), values: strings(values) }
}

fn rpush(key: &str, values: &[&str]) -> Request {
    Request::RPush { key: key.to_string(), values: strings(values) }
}

fn lpop(key: &str) -> Request {
    Request::LPop { key: key.to_string(), count: None }
}

fn rpop(key: &str) -> Request {
    Request::RPop { key: key.to_string(), count: None }
}

fn lrange(key: &str, start: i64, stop: i64) -> Request {
    Request::LRange { key: key.to_string(), start, stop }
}

fn llen(key: &str) -> Request {
    Request::LLen { key: key.to_string() }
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

fn error_text(reply: &Response) -> &str {
    match reply {
        Response::Error(message) => message,
        other => panic!("expected an error, got {:?}", other),
    }
}

fn list_header(cid: u64, head: u64, tail: u64) -> Vec<u8> {
    per_element_record(ValueType::List, None, &PerElementBody::List(ListBody { cid, head, tail }))
}

fn item_key(cid: u64, position: u64) -> Vec<u8> {
    keys::element_key(cid, keys::PART_MAIN, &position.to_be_bytes())
}

/// Write a per-element list by hand: the header, the directory record and
/// one record for each of `items`, the first at position `head`.
fn plant_list(raw: &rocksdb::DB, key: &str, cid: u64, head: u64, items: &[&str]) {
    raw.put(key, list_header(cid, head, head + items.len() as u64)).unwrap();
    raw.put(keys::directory_key(key.as_bytes()), cid.to_be_bytes()).unwrap();
    for (index, item) in items.iter().enumerate() {
        raw.put(item_key(cid, head + index as u64), item).unwrap();
    }
}

/// A deterministic generator (SplitMix64), so that a failure names a seed.
struct Rng(u64);

impl Rng {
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

    fn bytes(&mut self, max: u64) -> Vec<u8> {
        let len = self.below(max + 1);
        (0..len).map(|_| self.next() as u8).collect()
    }
}

// ---------------------------------------------------------------------------
// Golden bytes (specification section 23.4)
// ---------------------------------------------------------------------------

fn marker_record() -> (Vec<u8>, Vec<u8>) {
    (hex("00 64 69 73 6b 64 62 00 66 6f 72 6d 61 74"), hex("44 4b 44 42  02 00 00 00  02 00 00 00"))
}

#[tokio::test]
async fn a_per_element_list_has_the_golden_bytes() {
    // 23.3, inline.
    let mut db = Db::new(DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES);
    assert_eq!(db.cmd("RPUSH mylist a b").await, Response::Integer(2));
    assert_eq!(db.cmd("LPUSH mylist c").await, Response::Integer(3));
    assert_eq!(db.dump(), vec![marker_record(), (b"mylist".to_vec(), hex("21 00 03 01 63 01 61 01 62"))]);

    // 23.4: key `big`, collection 7, items `x y z`. Two items stay inline
    // here, and the next collection ID is made to be 7.
    let mut db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    db.raw(|raw| raw.put(keys::NEXT_CID_KEY, encode_next_cid(7)).unwrap());
    assert_eq!(db.cmd("RPUSH big x y z").await, Response::Integer(3));
    let next_cid = (keys::NEXT_CID_KEY.to_vec(), hex("00 00 00 00 00 00 04 07"));
    let expected = vec![
        (hex("00 01  00 00 00 00 00 00 00 07  00  80 00 00 00 00 00 00 00"), hex("78")),
        (hex("00 01  00 00 00 00 00 00 00 07  00  80 00 00 00 00 00 00 01"), hex("79")),
        (hex("00 01  00 00 00 00 00 00 00 07  00  80 00 00 00 00 00 00 02"), hex("7a")),
        (hex("00 02 62 69 67"), hex("00 00 00 00 00 00 00 07")),
        marker_record(),
        // A block of 1024 IDs from 7 on is reserved.
        next_cid.clone(),
        (
            hex("62 69 67"),
            hex("22 00  00 00 00 00 00 00 00 07  80 00 00 00 00 00 00 00  80 00 00 00 00 00 00 03"),
        ),
    ];
    assert_eq!(db.dump(), expected);
    assert_eq!(items(&db.cmd("LRANGE big 0 -1").await), ["x", "y", "z"]);

    // After `LPUSH big w`: one more item record, below the others, and the
    // header's head one lower. Nothing else changed.
    assert_eq!(db.cmd("LPUSH big w").await, Response::Integer(4));
    let mut after = expected.clone();
    after.insert(0, (hex("00 01  00 00 00 00 00 00 00 07  00  7f ff ff ff ff ff ff ff"), hex("77")));
    after[7].1 = hex("22 00  00 00 00 00 00 00 00 07  7f ff ff ff ff ff ff ff  80 00 00 00 00 00 00 03");
    assert_eq!(db.dump(), after);
    assert_eq!(items(&db.cmd("LRANGE big 0 -1").await), ["w", "x", "y", "z"]);
    db.check();

    // `RPUSH big v`: the record at the old tail, and the tail one higher.
    assert_eq!(db.cmd("RPUSH big v").await, Response::Integer(5));
    after.insert(4, (hex("00 01  00 00 00 00 00 00 00 07  00  80 00 00 00 00 00 00 03"), hex("76")));
    after[8].1 = hex("22 00  00 00 00 00 00 00 00 07  7f ff ff ff ff ff ff ff  80 00 00 00 00 00 00 04");
    assert_eq!(db.dump(), after);

    // DEL leaves nothing of it.
    assert_eq!(db.cmd("DEL big").await, Response::Integer(1));
    assert_eq!(db.dump(), vec![marker_record(), next_cid]);
}

// ---------------------------------------------------------------------------
// Every command, both encodings
// ---------------------------------------------------------------------------

/// Items with every kind of content a client can send.
const ODD_ITEMS: [&str; 8] = ["", " ", "a b", "line\nbreak\r\n", "\0nul\0", "\u{fc}n\u{ef}c\u{f6}d\u{e9} \u{1f980}", "x", ""];

fn list_script() -> Vec<Request> {
    let key = |name: &str| name.to_string();
    let mut script = vec![
        // A key that does not exist.
        lrange("l", 0, -1),
        llen("l"),
        lpop("l"),
        rpop("l"),
        Request::Type { key: key("l") },
        // Growing at the tail, then at the head.
        rpush("l", &["a"]),
        rpush("l", &["b", "c", "d", "e"]),
        lrange("l", 0, -1),
        lpush("l", &["x", "y", "z"]),
        lrange("l", 0, -1),
        llen("l"),
        Request::Type { key: key("l") },
        Request::Exists { keys: vec![key("l")] },
        lpush("l", &["w"]),
        rpush("l", &["f"]),
        lrange("l", 0, -1),
    ];
    // Every pair of indexes around a list of ten items.
    for start in -13..=13 {
        for stop in -13..=13 {
            script.push(lrange("l", start, stop));
        }
    }
    for (start, stop) in [
        (i64::MIN, i64::MAX),
        (i64::MAX, i64::MIN),
        (0, i64::MAX),
        (i64::MIN, 0),
        (i64::MIN, i64::MIN),
        (i64::MAX, i64::MAX),
        (i64::MIN + 1, -1),
        (5, i64::MAX - 1),
    ] {
        script.push(lrange("l", start, stop));
    }
    script.extend([
        // Pops from both ends.
        lpop("l"),
        rpop("l"),
        lrange("l", 0, -1),
        llen("l"),
        // A push with no values, on a list and on nothing.
        Request::LPush { key: key("l"), values: Vec::new() },
        Request::RPush { key: key("l"), values: Vec::new() },
        lrange("l", 0, -1),
        Request::RPush { key: key("empty"), values: Vec::new() },
        Request::Type { key: key("empty") },
        llen("empty"),
        lrange("empty", 0, -1),
        lpop("empty"),
        rpop("empty"),
        Request::Type { key: key("empty") },
        Request::LPush { key: key("empty"), values: Vec::new() },
        rpush("empty", &["a", "b", "c", "d", "e", "f"]),
        lrange("empty", 0, -1),
        // Items of every content.
        rpush("odd", &ODD_ITEMS),
        lpush("odd", &ODD_ITEMS),
        lrange("odd", 0, -1),
        llen("odd"),
        lrange("odd", 7, 8),
        lpop("odd"),
        rpop("odd"),
        rpop("odd"),
        lpop("odd"),
        lrange("odd", 0, -1),
        rpush("long", &[&"long item ".repeat(40), "short", &"another ".repeat(30)]),
        lrange("long", 0, -1),
        lpop("long"),
        llen("long"),
        // Other types at a list's key and a list at other types' keys.
        Request::Set { key: key("text"), value: key("v") },
        lpush("text", &["a"]),
        rpush("text", &["a"]),
        lpop("text"),
        rpop("text"),
        lrange("text", 0, -1),
        llen("text"),
        Request::Get { key: key("l") },
        Request::SAdd { key: key("l"), members: strings(&["a"]) },
        Request::HGetAll { key: key("l") },
        Request::Append { key: key("l"), value: key("x") },
        lrange("l", 0, -1),
    ]);
    // Drained from the head, to nothing, and started again.
    for _ in 0..10 {
        script.extend([lpop("l"), llen("l"), lrange("l", 0, -1), lrange("l", -2, -1)]);
    }
    script.extend([
        Request::Type { key: key("l") },
        Request::Exists { keys: vec![key("l")] },
        lpush("l", &["1", "2", "3", "4", "5", "6", "7"]),
        lrange("l", 0, -1),
    ]);
    // Drained from the tail.
    for _ in 0..8 {
        script.extend([rpop("l"), llen("l"), lrange("l", 0, -1), lrange("l", 0, 1)]);
    }
    script.extend([
        // One item pushed and popped, at both ends.
        rpush("l", &["only"]),
        rpop("l"),
        lpush("l", &["only"]),
        lpop("l"),
        Request::Type { key: key("l") },
        // Deleted and overwritten whole.
        rpush("l", &["a", "b", "c", "d", "e", "f"]),
        Request::Del { keys: vec![key("l"), key("empty")] },
        lrange("l", 0, -1),
        llen("empty"),
        rpush("l", &["a", "b", "c", "d", "e", "f"]),
        Request::Set { key: key("l"), value: key("now text") },
        llen("l"),
        Request::Del { keys: vec![key("l")] },
        lpush("l", &["a", "b", "c", "d", "e", "f"]),
        lrange("l", 0, -1),
    ]);
    script
}

#[tokio::test]
async fn every_list_command_agrees_with_format_1_in_both_encodings() {
    let script = list_script();
    let reference = Db::format1();
    let mut expected = Vec::new();
    for request in &script {
        expected.push(reference.run(request.clone()).await);
    }
    // Sanity: the script reads what it is meant to read.
    assert!(expected.contains(&Response::Error(WRONGTYPE.to_string())));
    assert!(expected.iter().any(|reply| matches!(reply, Response::Array(items) if items.len() == 10)));
    assert!(expected.iter().any(|reply| matches!(reply, Response::Array(items) if items.len() == 16)));

    // (inline up to entries, bytes, conversions at least, emptied at least)
    for (entries, bytes, conversions, emptied) in [
        (DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES, 0, 0),
        (0, DEFAULT_INLINE_MAX_BYTES, 8, 4),
        (4, DEFAULT_INLINE_MAX_BYTES, 6, 2),
        (DEFAULT_INLINE_MAX_ENTRIES, 12, 6, 2),
    ] {
        let db = Db::new(entries, bytes);
        for (step, request) in script.iter().enumerate() {
            let reply = db.run(request.clone()).await;
            assert_eq!(reply, expected[step], "thresholds {}/{}, step {}: {:?}", entries, bytes, step, request);
            db.check();
        }
        let (converted, drained, _) = db.counters();
        assert!(
            converted >= conversions && drained >= emptied,
            "thresholds {}/{}: {} conversions, {} lists emptied",
            entries,
            bytes,
            converted,
            drained
        );
        // The whole-value reads agree too.
        for key in ["l", "empty", "odd", "long", "text"] {
            assert_eq!(db.storage().get(key).await.unwrap(), reference.storage().get(key).await.unwrap(), "{}", key);
        }
    }
}

#[tokio::test]
async fn random_pushes_pops_and_ranges_match_a_model() {
    for seed in 1..=4u64 {
        let mut rng = Rng(seed);
        let mut db = Db::new(3, 64);
        let names = ["a", "b", "c"];
        let mut model: Vec<VecDeque<String>> = vec![VecDeque::new(); names.len()];
        let mut counter = 0u64;
        let (mut conversions, mut emptied) = (0, 0);
        for step in 0..1500 {
            let which = rng.below(names.len() as u64) as usize;
            let (key, list) = (names[which], &mut model[which]);
            let context = format!("seed {}, step {}, key {}", seed, step, key);
            // Bursts: the kind of operation changes slowly, so lists grow
            // long, drain to nothing and grow again.
            // Two fifths of the time a list grows, the rest it drains.
            let phase = ((step / 60 + which) % 5).min(2);
            let choice = match (phase, rng.below(10)) {
                (0, 0..=3) | (1, 0..=1) => 0,
                (0, 4..=7) | (1, 2..=3) => 1,
                (1, 4..=5) | (2, 0..=3) => 2,
                (1, 6..=7) | (2, 4..=7) => 3,
                _ => 4,
            };
            match choice {
                0 | 1 => {
                    let values: Vec<String> = (0..1 + rng.below(4))
                        .map(|_| {
                            counter += 1;
                            if rng.below(8) == 0 {
                                format!("{}-{}", counter, "x".repeat(40))
                            } else {
                                counter.to_string()
                            }
                        })
                        .collect();
                    let request = if choice == 0 {
                        values.iter().for_each(|value| list.push_front(value.clone()));
                        Request::LPush { key: key.to_string(), values }
                    } else {
                        list.extend(values.iter().cloned());
                        Request::RPush { key: key.to_string(), values }
                    };
                    assert_eq!(db.run(request).await, Response::Integer(list.len() as i64), "{}", context);
                }
                2 | 3 => {
                    let (request, popped) = if choice == 2 { (lpop(key), list.pop_front()) } else { (rpop(key), list.pop_back()) };
                    assert_eq!(db.run(request).await, popped.map_or(Response::Null, |item| text(&item)), "{}", context);
                }
                _ => {
                    let len = list.len() as i64;
                    let start = rng.below(2 * len as u64 + 7) as i64 - len - 3;
                    let stop = rng.below(2 * len as u64 + 7) as i64 - len - 3;
                    let from = if start < 0 { (len + start).max(0) } else { start.min(len) };
                    let to = if stop < 0 { len + stop } else { stop.min(len - 1) };
                    let expected: Vec<String> =
                        if to < from { Vec::new() } else { list.range(from as usize..=to as usize).cloned().collect() };
                    assert_eq!(items(&db.run(lrange(key, start, stop)).await), expected, "{} LRANGE {} {}", context, start, stop);
                    assert_eq!(db.run(llen(key)).await, Response::Integer(len), "{}", context);
                }
            }
            if step % 100 == 99 {
                db.check();
                if step % 500 == 499 {
                    // The counters are those of one opening.
                    conversions += db.counters().0;
                    emptied += db.counters().1;
                    db.reopen();
                }
                for (name, list) in names.iter().zip(&model) {
                    let expected: Vec<String> = list.iter().cloned().collect();
                    assert_eq!(items(&db.run(lrange(name, 0, -1)).await), expected, "seed {}, step {}", seed, step);
                    let stored = db.storage().get(name).await.unwrap();
                    assert_eq!(stored, (!expected.is_empty()).then_some(DataType::List(expected)), "seed {}, step {}", seed, step);
                }
            }
        }
        assert!(conversions >= 5 && emptied >= 2, "seed {}: {} lists converted, {} emptied", seed, conversions, emptied);
    }
}

// ---------------------------------------------------------------------------
// Thresholds and conversion
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_list_is_inline_up_to_the_entry_threshold_and_per_element_above_it() {
    let mut db = Db::new(4, DEFAULT_INLINE_MAX_BYTES);
    assert_eq!(db.run(lpush("l", &["a", "b", "c", "d"])).await, Response::Integer(4));
    assert!(!db.is_per_element("l"));
    assert_eq!(db.counters(), (0, 0, 0));
    // The fifth and sixth items make it per-element. Item `i` of the list
    // as it now reads is at position 2^63 + i.
    assert_eq!(db.run(lpush("l", &["e", "f"])).await, Response::Integer(6));
    assert_eq!(db.list("l"), Some(ListBody { cid: 1, head: MIDDLE, tail: MIDDLE + 6 }));
    assert_eq!(db.counters(), (1, 0, 0));
    assert_eq!(items(&db.run(lrange("l", 0, -1)).await), ["f", "e", "d", "c", "b", "a"]);
    let records = db.dump();
    for (index, item) in ["f", "e", "d", "c", "b", "a"].iter().enumerate() {
        assert_eq!(records[index], (item_key(1, MIDDLE + index as u64), item.as_bytes().to_vec()));
    }
    assert_eq!(records.len(), 6 + 4, "six items, the directory record, the marker, the ID record and the header");
    db.check();

    // Exactly at the threshold by RPUSH, and one above it.
    assert_eq!(db.run(rpush("r", &["a", "b", "c"])).await, Response::Integer(3));
    assert_eq!(db.run(rpush("r", &["d"])).await, Response::Integer(4));
    assert!(!db.is_per_element("r"));
    assert_eq!(db.run(rpush("r", &["e"])).await, Response::Integer(5));
    assert!(db.is_per_element("r"));
    assert_eq!(items(&db.run(lrange("r", 0, -1)).await), ["a", "b", "c", "d", "e"]);
    // A new list that is too long from its first command.
    assert_eq!(db.run(rpush("n", &["a", "b", "c", "d", "e"])).await, Response::Integer(5));
    assert!(db.is_per_element("n"));
    db.check();
}

#[tokio::test]
async fn a_list_is_inline_up_to_the_byte_threshold_and_per_element_above_it() {
    // An inline list record is two bytes of header, one of count, and one
    // length byte with each short item.
    let db = Db::new(DEFAULT_INLINE_MAX_ENTRIES, 20);
    assert_eq!(db.run(rpush("l", &["aaaaaaaa"])).await, Response::Integer(1));
    assert_eq!(db.run(rpush("l", &["bbbbbbb"])).await, Response::Integer(2));
    assert_eq!(db.storage().get_type("l").await.unwrap(), Some("list".to_string()));
    assert!(!db.is_per_element("l"), "a record of exactly 20 bytes is inline");
    assert_eq!(db.run(rpush("m", &["aaaaaaaa"])).await, Response::Integer(1));
    assert_eq!(db.run(lpush("m", &["bbbbbbbb"])).await, Response::Integer(2));
    assert_eq!(db.list("m"), Some(ListBody { cid: 1, head: MIDDLE, tail: MIDDLE + 2 }), "21 bytes are not");
    assert_eq!(items(&db.run(lrange("m", 0, -1)).await), ["bbbbbbbb", "aaaaaaaa"]);
    // One item that is too long alone.
    assert_eq!(db.run(rpush("one", &["an item of more than twenty bytes"])).await, Response::Integer(1));
    assert_eq!(db.list("one"), Some(ListBody { cid: 2, head: MIDDLE, tail: MIDDLE + 1 }));
    assert_eq!(db.run(rpop("one")).await, text("an item of more than twenty bytes"));
    assert_eq!(db.cmd("EXISTS one").await, Response::Integer(0));
    db.check();
}

#[tokio::test]
async fn a_per_element_list_never_goes_back_to_inline() {
    let db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    assert_eq!(db.run(rpush("l", &["a", "b", "c", "d"])).await, Response::Integer(4));
    assert_eq!(db.list("l"), Some(ListBody { cid: 1, head: MIDDLE, tail: MIDDLE + 4 }));
    // Down to one item: the same collection, its positions never renumbered.
    assert_eq!(db.run(lpop("l")).await, text("a"));
    assert_eq!(db.run(rpop("l")).await, text("d"));
    assert_eq!(db.list("l"), Some(ListBody { cid: 1, head: MIDDLE + 1, tail: MIDDLE + 3 }));
    assert_eq!(db.run(lpop("l")).await, text("b"));
    assert_eq!(db.list("l"), Some(ListBody { cid: 1, head: MIDDLE + 2, tail: MIDDLE + 3 }));
    assert_eq!(items(&db.run(lrange("l", 0, -1)).await), ["c"]);
    assert_eq!(db.run(llen("l")).await, Response::Integer(1));
    // It grows again in place.
    assert_eq!(db.run(lpush("l", &["x"])).await, Response::Integer(2));
    assert_eq!(db.list("l"), Some(ListBody { cid: 1, head: MIDDLE + 1, tail: MIDDLE + 3 }));
    assert_eq!(db.counters(), (1, 0, 0));

    // The last item gone: no header, no directory record, no item record.
    assert_eq!(db.run(rpop("l")).await, text("c"));
    assert_eq!(db.run(rpop("l")).await, text("x"));
    assert_eq!(db.counters(), (1, 1, 0));
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));
    assert_eq!(db.cmd("TYPE l").await, text("none"));
    assert_eq!(db.run(rpop("l")).await, Response::Null);

    // The next list at the key starts inline and gets a new ID when it grows.
    assert_eq!(db.run(rpush("l", &["a"])).await, Response::Integer(1));
    assert!(!db.is_per_element("l"));
    assert_eq!(db.run(lpush("l", &["b", "c"])).await, Response::Integer(3));
    assert_eq!(db.list("l"), Some(ListBody { cid: 2, head: MIDDLE, tail: MIDDLE + 3 }));
    // Emptied from the head this time.
    for expected in ["c", "b", "a"] {
        assert_eq!(db.run(lpop("l")).await, text(expected));
    }
    assert_eq!(db.counters(), (2, 2, 0));
    assert_eq!(db.check().headers, 0);
}

#[tokio::test]
async fn either_encoding_is_read_and_written_whatever_the_thresholds_are_now() {
    let mut db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    db.run(rpush("small", &["a", "b", "c"])).await;
    assert!(db.is_per_element("small"));

    // A per-element list of three items under the default thresholds.
    db.reopen_with_thresholds(DEFAULT_INLINE_MAX_ENTRIES, DEFAULT_INLINE_MAX_BYTES);
    assert_eq!(items(&db.run(lrange("small", 0, -1)).await), ["a", "b", "c"]);
    assert_eq!(db.run(rpush("small", &["d"])).await, Response::Integer(4));
    assert_eq!(db.run(lpop("small")).await, text("a"));
    assert_eq!(db.list("small"), Some(ListBody { cid: 1, head: MIDDLE + 1, tail: MIDDLE + 4 }));

    // An inline list of a hundred items under thresholds of two.
    let numbers: Vec<String> = (0..100).map(|n| format!("item{:02}", n)).collect();
    db.run(Request::RPush { key: "large".to_string(), values: numbers.clone() }).await;
    assert!(!db.is_per_element("large"));
    db.reopen_with_thresholds(2, DEFAULT_INLINE_MAX_BYTES);
    assert_eq!(items(&db.run(lrange("large", 0, -1)).await), numbers);
    assert_eq!(items(&db.run(lrange("large", 40, 42)).await), numbers[40..=42]);
    assert_eq!(db.run(llen("large")).await, Response::Integer(100));
    assert!(!db.is_per_element("large"), "a read converts nothing");
    // The next write stores it as the thresholds now say, a pop included.
    assert_eq!(db.run(rpop("large")).await, text("item99"));
    assert_eq!(db.list("large").map(|body| (body.head, body.tail)), Some((MIDDLE, MIDDLE + 99)));
    assert_eq!(items(&db.run(lrange("large", 0, -1)).await), numbers[..99]);
    db.check();
}

// ---------------------------------------------------------------------------
// What each command reads
// ---------------------------------------------------------------------------

#[tokio::test]
async fn llen_comes_from_the_header_and_lrange_reads_only_its_window() {
    let mut db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    let numbers: Vec<String> = (0..50).map(|n| format!("n{:02}", n)).collect();
    db.run(Request::RPush { key: "l".to_string(), values: numbers.clone() }).await;
    assert_eq!(db.list("l"), Some(ListBody { cid: 1, head: MIDDLE, tail: MIDDLE + 50 }));

    // Items 10 and 30 lose their records. Every window that does not hold
    // them reads as before, which it could not if a read started at the
    // head or went on past its last index; a window that does hold one of
    // them is an error, not a shorter or shifted reply.
    db.raw(|raw| {
        raw.delete(item_key(1, MIDDLE + 10)).unwrap();
        raw.delete(item_key(1, MIDDLE + 30)).unwrap();
    });
    assert_eq!(db.run(llen("l")).await, Response::Integer(50), "LLEN is the header's number");
    for (start, stop) in [(0, 9), (11, 29), (31, -1), (-19, -1), (11, 11), (29, 29), (31, 49), (45, 500), (-39, -21)] {
        let from = if start < 0 { 50 + start } else { start } as usize;
        let to = if stop < 0 { 50 + stop } else { stop.min(49) } as usize;
        assert_eq!(items(&db.run(lrange("l", start, stop)).await), numbers[from..=to], "LRANGE {} {}", start, stop);
    }
    for (start, stop) in [(0, 10), (10, 10), (0, -1), (9, 11), (29, 31), (30, 30), (-20, -20), (-40, -1), (10, 29)] {
        let reply = db.run(lrange("l", start, stop)).await;
        let message = error_text(&reply);
        assert!(message.contains(CORRUPT) && message.contains("\"l\""), "LRANGE {} {}: {}", start, stop, message);
    }
    let problems = db.report().problems;
    assert_eq!(problems.iter().filter(|problem| problem.contains("1 list items are missing")).count(), 2, "{:#?}", problems);
    assert!(problems.iter().any(|problem| problem.contains("the header counts 50 items but 48 item records exist")));
    // Pops at the ends read one record each and are not disturbed.
    assert_eq!(db.run(lpop("l")).await, text("n00"));
    assert_eq!(db.run(rpop("l")).await, text("n49"));
    assert_eq!(db.run(llen("l")).await, Response::Integer(48));
}

// ---------------------------------------------------------------------------
// The ends of the position space, and the neighbours of a list
// ---------------------------------------------------------------------------

/// Two lists side by side at the very ends of their position ranges:
/// `high` (collection 7) with two items just below the last position, and
/// `low` (collection 8) with two items just above position 0. The last
/// record of `high` and the first of `low` are neighbours in the database.
fn db_at_the_ends() -> Db {
    let mut db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    db.raw(|raw| {
        raw.put(keys::NEXT_CID_KEY, encode_next_cid(1025)).unwrap();
        plant_list(raw, "high", 7, u64::MAX - 3, &["y", "z"]);
        plant_list(raw, "low", 8, 1, &["a", "b"]);
    });
    db
}

#[tokio::test]
async fn a_push_past_either_end_of_the_positions_is_refused_and_writes_nothing() {
    let mut db = db_at_the_ends();
    db.check();
    assert_eq!(items(&db.run(lrange("high", 0, -1)).await), ["y", "z"]);
    assert_eq!(items(&db.run(lrange("low", 0, -1)).await), ["a", "b"]);
    assert_eq!(db.run(llen("high")).await, Response::Integer(2));

    let refused = |reply: Response| {
        let message = error_text(&reply).to_string();
        assert!(message.contains(EXHAUSTED), "{}", message);
    };

    // The head: one position is left below `low`.
    let before = db.dump();
    refused(db.run(lpush("low", &["p", "q"])).await);
    assert_eq!(db.dump(), before, "a push that does not fit writes none of its values");
    assert_eq!(db.run(lpush("low", &["p"])).await, Response::Integer(3));
    assert_eq!(db.list("low"), Some(ListBody { cid: 8, head: 0, tail: 3 }));
    assert_eq!(items(&db.run(lrange("low", 0, -1)).await), ["p", "a", "b"]);
    assert_eq!(items(&db.run(lrange("low", 0, 0)).await), ["p"]);
    let before = db.dump();
    assert!(before.contains(&(item_key(8, 0), b"p".to_vec())));
    refused(db.run(lpush("low", &["q"])).await);
    refused(db.run(lpush("low", &["q", "r", "s"])).await);
    assert_eq!(db.dump(), before);
    // A push of nothing is not a push.
    assert_eq!(db.run(Request::LPush { key: "low".to_string(), values: Vec::new() }).await, Response::Integer(3));
    // The other end is as free as ever.
    assert_eq!(db.run(rpush("low", &["c"])).await, Response::Integer(4));
    db.check();

    // The tail: one position is left above `high`.
    let before = db.dump();
    refused(db.run(rpush("high", &["1", "2"])).await);
    assert_eq!(db.dump(), before);
    assert_eq!(db.run(rpush("high", &["1"])).await, Response::Integer(3));
    assert_eq!(db.list("high"), Some(ListBody { cid: 7, head: u64::MAX - 3, tail: u64::MAX }));
    let before = db.dump();
    assert!(before.contains(&(item_key(7, u64::MAX - 1), b"1".to_vec())));
    refused(db.run(rpush("high", &["2"])).await);
    assert_eq!(db.dump(), before);
    assert_eq!(db.run(Request::RPush { key: "high".to_string(), values: Vec::new() }).await, Response::Integer(3));
    assert_eq!(db.run(lpush("high", &["x"])).await, Response::Integer(4));
    db.check();

    // Reads at the very ends: the last record of collection 7 and the
    // first of collection 8 are next to each other.
    assert_eq!(items(&db.run(lrange("high", 0, -1)).await), ["x", "y", "z", "1"]);
    assert_eq!(items(&db.run(lrange("high", -1, -1)).await), ["1"]);
    assert_eq!(items(&db.run(lrange("high", -2, 100)).await), ["z", "1"]);
    assert_eq!(items(&db.run(lrange("low", 0, -1)).await), ["p", "a", "b", "c"]);
    assert_eq!(db.storage().get("high").await.unwrap(), Some(DataType::List(strings(&["x", "y", "z", "1"]))));
    assert_eq!(db.storage().get("low").await.unwrap(), Some(DataType::List(strings(&["p", "a", "b", "c"]))));

    // A pop frees the position again.
    assert_eq!(db.run(rpop("high")).await, text("1"));
    assert_eq!(db.run(rpush("high", &["2"])).await, Response::Integer(4));
    refused(db.run(rpush("high", &["3"])).await);
    assert_eq!(db.run(lpop("low")).await, text("p"));
    assert_eq!(db.run(lpush("low", &["q"])).await, Response::Integer(4));
    refused(db.run(lpush("low", &["r"])).await);
    db.check();

    // Each drains to nothing from the end that touches the other, and
    // never hands out the other's items.
    for expected in ["2", "z", "y", "x"] {
        assert_eq!(db.run(rpop("high")).await, text(expected));
        assert_eq!(items(&db.run(lrange("low", 0, -1)).await), ["q", "a", "b", "c"]);
    }
    assert_eq!(db.run(rpop("high")).await, Response::Null);
    for expected in ["q", "a", "b", "c"] {
        assert_eq!(db.run(lpop("low")).await, text(expected));
    }
    assert_eq!(db.run(lpop("low")).await, Response::Null);
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));
    assert_eq!(db.counters(), (0, 2, 0));
}

#[tokio::test]
async fn a_list_never_reads_the_records_of_a_neighbouring_collection_or_part() {
    // Three lists with adjacent collection IDs. The header of `mid` (7)
    // counts three items, at positions 0, 1 and 2, but it has only the one
    // at position 1. Around it lie records that a read with a wrong bound
    // would return: the last item of `before` (6) at the highest position,
    // a record of collection 7 in part 01 at position 0, and the first item
    // of `after` (8) at position 0.
    let mut db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    db.raw(|raw| {
        raw.put(keys::NEXT_CID_KEY, encode_next_cid(1025)).unwrap();
        plant_list(raw, "before", 6, u64::MAX - 2, &["b1", "b2"]);
        raw.put("mid", list_header(7, 0, 3)).unwrap();
        raw.put(keys::directory_key(b"mid"), 7u64.to_be_bytes()).unwrap();
        raw.put(item_key(7, 1), "m1").unwrap();
        raw.put(keys::element_key(7, 1, &0u64.to_be_bytes()), "other part").unwrap();
        raw.put(keys::element_key(7, 1, &2u64.to_be_bytes()), "other part").unwrap();
        plant_list(raw, "after", 8, 0, &["a1", "a2"]);
    });
    let before = db.dump();
    let corrupt = |reply: Response, what: &str| {
        let message = error_text(&reply).to_string();
        assert!(message.contains(CORRUPT) && message.contains("\"mid\""), "{}: {}", what, message);
    };
    assert_eq!(db.run(llen("mid")).await, Response::Integer(3));
    assert_eq!(items(&db.run(lrange("mid", 1, 1)).await), ["m1"]);
    assert_eq!(items(&db.run(lrange("mid", 5, 9)).await), Vec::<String>::new());
    for (start, stop) in [(0, 0), (0, 1), (0, -1), (1, 2), (2, 2), (-1, -1), (-3, -3)] {
        corrupt(db.run(lrange("mid", start, stop)).await, &format!("LRANGE {} {}", start, stop));
    }
    corrupt(db.run(lpop("mid")).await, "LPOP");
    corrupt(db.run(rpop("mid")).await, "RPOP");
    assert!(db.storage().get("mid").await.unwrap_err().to_string().contains(CORRUPT));
    // The neighbours read whole, each right up to its end.
    assert_eq!(items(&db.run(lrange("before", 0, -1)).await), ["b1", "b2"]);
    assert_eq!(items(&db.run(lrange("before", -1, -1)).await), ["b2"]);
    assert_eq!(items(&db.run(lrange("after", 0, -1)).await), ["a1", "a2"]);
    assert_eq!(items(&db.run(lrange("after", 0, 0)).await), ["a1"]);
    assert_eq!(db.dump(), before, "nothing was written by a command that failed");
    // The checker names what is wrong with `mid` and nothing else.
    let problems = db.report().problems;
    assert!(problems.iter().all(|problem| problem.contains("key \"mid\" (collection 7)")), "{:#?}", problems);
    assert!(problems.iter().any(|problem| problem.contains("a record in part 0x01, which a list does not have")));
    assert!(problems.iter().any(|problem| problem.contains("the header counts 3 items but 1 item records exist")));

    // Pushes need no item: they extend the list where its header says.
    // Then the list with a hole is removed whole, with everything under its
    // ID and nothing under its neighbours'.
    assert_eq!(db.run(rpush("mid", &["m3"])).await, Response::Integer(4));
    assert_eq!(items(&db.run(lrange("mid", 3, 3)).await), ["m3"]);
    assert_eq!(db.cmd("DEL mid").await, Response::Integer(1));
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (2, 4, 2));
    assert_eq!(db.run(rpop("before")).await, text("b2"));
    assert_eq!(db.run(rpop("before")).await, text("b1"));
    assert_eq!(db.run(lpop("after")).await, text("a1"));
    assert_eq!(db.run(lpop("after")).await, text("a2"));
    assert_eq!(db.check().headers, 0);
}

#[tokio::test]
async fn headers_and_items_that_cannot_be_right_are_errors_not_panics() {
    let mut db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    db.raw(|raw| {
        raw.put(keys::NEXT_CID_KEY, encode_next_cid(1025)).unwrap();
        // A list that claims every position there is, and one that claims
        // more than a reply can count.
        raw.put("all", list_header(3, 0, u64::MAX)).unwrap();
        raw.put("half", list_header(4, 5, 5 + (1 << 63))).unwrap();
        raw.put(item_key(3, 0), "first").unwrap();
        raw.put(item_key(3, u64::MAX - 1), "last").unwrap();
        raw.put(item_key(4, 5), "first").unwrap();
        // The longest list a reply can count, with two items present.
        raw.put("long", list_header(5, 0, i64::MAX as u64)).unwrap();
        raw.put(item_key(5, 0), "first").unwrap();
        raw.put(item_key(5, 1), "second").unwrap();
        // Items that are not text.
        plant_list(raw, "bytes", 6, MIDDLE, &["ok"]);
        raw.put("bytes", list_header(6, MIDDLE, MIDDLE + 2)).unwrap();
        raw.put(item_key(6, MIDDLE + 1), [0xff, 0xfe]).unwrap();
        // A header body of another type's shape, and one cut short.
        raw.put("counted", hex("22 00  00 00 00 00 00 00 00 09  02")).unwrap();
        raw.put("short", hex("22 00  00 00 00 00 00 00 00 09  80 00 00 00 00 00 00 00")).unwrap();
        raw.put("backwards", list_header(9, 7, 8).iter().copied().take(10).chain(hex("00 00 00 00 00 00 00 08  00 00 00 00 00 00 00 07")).collect::<Vec<u8>>()).unwrap();
    });
    let corrupt = |reply: Response, key: &str, what: &str| {
        let message = error_text(&reply).to_string();
        assert!(message.contains(CORRUPT) && message.contains(&format!("{:?}", key)), "{} {}: {}", what, key, message);
    };
    for key in ["all", "half"] {
        corrupt(db.run(llen(key)).await, key, "LLEN");
        for (start, stop) in [(0, -1), (0, 0), (-1, -1), (i64::MIN, i64::MAX)] {
            corrupt(db.run(lrange(key, start, stop)).await, key, "LRANGE");
        }
        assert!(db.storage().get(key).await.is_err());
    }
    // A push to either is refused, for the reason that comes first.
    assert!(error_text(&db.run(rpush("all", &["x"])).await).contains(EXHAUSTED));
    assert!(error_text(&db.run(lpush("all", &["x"])).await).contains(EXHAUSTED));
    corrupt(db.run(rpush("half", &["x"])).await, "half", "RPUSH");
    corrupt(db.run(lpush("half", &["x"])).await, "half", "LPUSH");
    // The ends of such a list can still be popped.
    assert_eq!(db.run(lpop("all")).await, text("first"));
    assert_eq!(db.run(rpop("all")).await, text("last"));
    assert_eq!(db.run(lpop("half")).await, text("first"));

    assert_eq!(db.run(llen("long")).await, Response::Integer(i64::MAX));
    assert_eq!(items(&db.run(lrange("long", 0, 1)).await), ["first", "second"]);
    assert_eq!(items(&db.run(lrange("long", i64::MIN, 0)).await), ["first"]);
    for (start, stop) in [(0, -1), (0, 2), (-1, -1), (i64::MAX - 1, i64::MAX), (i64::MIN, i64::MAX)] {
        corrupt(db.run(lrange("long", start, stop)).await, "long", "LRANGE");
    }
    corrupt(db.run(rpush("long", &["x"])).await, "long", "RPUSH");
    assert_eq!(db.run(lpop("long")).await, text("first"));
    assert_eq!(db.run(rpush("long", &["x"])).await, Response::Integer(i64::MAX));

    assert_eq!(items(&db.run(lrange("bytes", 0, 0)).await), ["ok"]);
    corrupt(db.run(lrange("bytes", 0, -1)).await, "bytes", "LRANGE");
    corrupt(db.run(rpop("bytes")).await, "bytes", "RPOP");
    assert_eq!(db.run(lpop("bytes")).await, text("ok"));

    for key in ["counted", "short", "backwards"] {
        for request in [llen(key), lrange(key, 0, -1), lpop(key), rpop(key), lpush(key, &["x"]), rpush(key, &["x"])] {
            corrupt(db.run(request).await, key, "a list command");
        }
        assert!(db.storage().get(key).await.is_err());
        assert_eq!(db.storage().get_type(key).await.unwrap(), Some("list".to_string()));
    }
    assert!(!db.report().is_clean());
}

#[tokio::test]
async fn list_commands_survive_arbitrary_headers_and_item_records() {
    let mut rng = Rng(0x115_7);
    let mut db = Db::new(3, 64);
    let edges = [0u64, 1, 2, MIDDLE - 1, MIDDLE, MIDDLE + 1, i64::MAX as u64 + 5, u64::MAX - 2, u64::MAX - 1, u64::MAX];
    let (mut failed, mut answered, mut problems) = (0u64, 0u64, 0usize);
    for round in 0..8 {
        let names: Vec<String> = (0..40).map(|n| format!("k{}", n)).collect();
        db.raw(|raw| {
            for (key, _) in dump_of(raw) {
                if key != keys::NEXT_CID_KEY && !key.starts_with(b"\x00diskdb") {
                    raw.delete(key).unwrap();
                }
            }
            raw.put(keys::NEXT_CID_KEY, encode_next_cid(1025)).unwrap();
            // Item records under a few collection IDs: positions near the
            // ones the headers below name, suffixes of the wrong length,
            // other parts, values of any bytes.
            for _ in 0..500 {
                let cid = 1 + rng.below(5);
                let part = [0u8, 0, 0, 0, 1, 0xff][rng.below(6) as usize];
                let suffix = match rng.below(8) {
                    0 => rng.bytes(10),
                    1 => rng.next().to_be_bytes().to_vec(),
                    _ => edges[rng.below(edges.len() as u64) as usize].wrapping_add(rng.below(7)).wrapping_sub(3).to_be_bytes().to_vec(),
                };
                let value = match rng.below(3) {
                    0 => rng.bytes(8),
                    1 => Vec::new(),
                    _ => format!("v{}", rng.below(100)).into_bytes(),
                };
                raw.put(keys::element_key(cid, part, &suffix), value).unwrap();
            }
            for name in &names {
                let edge = |rng: &mut Rng| edges[rng.below(edges.len() as u64) as usize].wrapping_add(rng.below(7)).wrapping_sub(3);
                let (head, tail) = (edge(&mut rng), edge(&mut rng));
                let mut body = Vec::new();
                body.extend((1 + rng.below(5)).to_be_bytes());
                body.extend(head.min(tail).to_be_bytes());
                body.extend(if rng.below(6) == 0 { head.min(tail).wrapping_add(rng.below(4)) } else { head.max(tail) }.to_be_bytes());
                match rng.below(8) {
                    0 => body.truncate(rng.below(24) as usize),
                    1 => body.push(rng.next() as u8),
                    2 => {
                        let at = rng.below(24) as usize;
                        body[at] = rng.next() as u8;
                    }
                    _ => {}
                }
                let mut record = if rng.below(5) == 0 { vec![0x22, 0x01, 0, 0, 0, 0, 0, 0, 0, rng.below(3) as u8] } else { vec![0x22, 0x00] };
                record.extend(body);
                raw.put(name.as_bytes(), record).unwrap();
                if rng.below(3) > 0 {
                    raw.put(keys::directory_key(name.as_bytes()), (1 + rng.below(5)).to_be_bytes()).unwrap();
                }
            }
        });
        db.clock.set(1);
        for name in &names {
            let requests = [
                llen(name),
                lrange(name, 0, -1),
                lrange(name, 0, 3),
                lrange(name, -3, -1),
                lrange(name, rng.next() as i64, rng.next() as i64),
                lrange(name, i64::MIN, i64::MAX),
                lpop(name),
                rpop(name),
                lpush(name, &["x", "y"]),
                rpush(name, &["x", "y"]),
                Request::LPush { key: name.clone(), values: Vec::new() },
                lrange(name, 0, 5),
                rpop(name),
                lpop(name),
                llen(name),
            ];
            for request in requests {
                match db.run(request.clone()).await {
                    Response::Error(message) => {
                        assert!(
                            (message.contains(CORRUPT) && message.contains(&format!("{:?}", name))) || message.contains(EXHAUSTED),
                            "{:?}: {}",
                            request,
                            message
                        );
                        failed += 1;
                    }
                    _ => answered += 1,
                }
            }
            let _ = db.storage().get(name).await;
            if round % 2 == 0 {
                // DEL removes whatever has a header that decodes.
                let _ = db.run(Request::Del { keys: vec![name.clone()] }).await;
            }
        }
        problems += db.report().problems.len();
    }
    assert!(failed > 500, "only {} commands failed; the records are too tame", failed);
    assert!(answered > 500, "only {} commands were answered; the records are too wild", answered);
    assert!(problems > 100, "the checker reported only {} problems", problems);
}

// ---------------------------------------------------------------------------
// The consistency checker
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_checker_reports_each_kind_of_damage_to_a_list() {
    let mut db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    db.run(rpush("l", &["a", "b", "c", "d", "e"])).await;
    db.run(rpush("other", &["a", "b", "c"])).await;
    db.close();
    let raw = raw_open(&db.path);
    let original = dump_of(&raw);
    let clean = check::verify(&raw).unwrap();
    assert!(clean.is_clean(), "{:?}", clean.problems);
    assert_eq!((clean.headers, clean.per_element_collections, clean.elements, clean.directory_records), (2, 2, 8, 2));
    assert_eq!(clean.collections[0].body, PerElementBody::List(ListBody { cid: 1, head: MIDDLE, tail: MIDDLE + 5 }));

    type Damage = Box<dyn Fn(&rocksdb::DB)>;
    let put = |key: Vec<u8>, value: Vec<u8>| -> Damage { Box::new(move |raw| raw.put(&key, &value).unwrap()) };
    let delete = |key: Vec<u8>| -> Damage { Box::new(move |raw| raw.delete(&key).unwrap()) };
    let at = |position: u64| format!("{:#018x}", position);
    let cases: Vec<(&str, Vec<Damage>, Vec<String>)> = vec![
        (
            "the first item lost",
            vec![delete(item_key(1, MIDDLE))],
            vec![format!("1 list items are missing: positions {} up to but not including {}", at(MIDDLE), at(MIDDLE + 1)), "the header counts 5 items but 4 item records exist".to_string()],
        ),
        (
            "an item in the middle lost",
            vec![delete(item_key(1, MIDDLE + 2))],
            vec![format!("1 list items are missing: positions {} up to but not including {}", at(MIDDLE + 2), at(MIDDLE + 3))],
        ),
        (
            "the last item lost",
            vec![delete(item_key(1, MIDDLE + 4))],
            vec![format!("1 list items are missing: positions {} up to but not including {}", at(MIDDLE + 4), at(MIDDLE + 5))],
        ),
        (
            "two runs of items lost",
            vec![delete(item_key(1, MIDDLE)), delete(item_key(1, MIDDLE + 1)), delete(item_key(1, MIDDLE + 3))],
            vec![
                format!("2 list items are missing: positions {} up to but not including {}", at(MIDDLE), at(MIDDLE + 2)),
                format!("1 list items are missing: positions {} up to but not including {}", at(MIDDLE + 3), at(MIDDLE + 4)),
                "the header counts 5 items but 2 item records exist".to_string(),
            ],
        ),
        (
            "every item lost",
            (0..5).map(|index| delete(item_key(1, MIDDLE + index))).collect(),
            vec![format!("5 list items are missing: positions {} up to but not including {}", at(MIDDLE), at(MIDDLE + 5))],
        ),
        (
            "an item below the head",
            vec![put(item_key(1, MIDDLE - 1), b"x".to_vec())],
            vec![format!("a list item at position {}, outside the header's positions", at(MIDDLE - 1))],
        ),
        (
            "an item at the tail",
            vec![put(item_key(1, MIDDLE + 5), b"x".to_vec())],
            vec![format!("a list item at position {}, outside the header's positions", at(MIDDLE + 5))],
        ),
        ("an item at position 0", vec![put(item_key(1, 0), b"x".to_vec())], vec![format!("a list item at position {}, outside", at(0))]),
        ("an item at the last position", vec![put(item_key(1, u64::MAX), b"x".to_vec())], vec![format!("a list item at position {}, outside", at(u64::MAX))]),
        (
            "a suffix that is too short",
            vec![put(keys::element_key(1, 0, &MIDDLE.to_be_bytes()[..7]), b"x".to_vec())],
            vec!["is not an eight-byte position".to_string()],
        ),
        (
            "a suffix that is too long",
            vec![put(keys::element_key(1, 0, &[&MIDDLE.to_be_bytes()[..], &[0]].concat()), b"x".to_vec())],
            vec!["is not an eight-byte position".to_string()],
        ),
        ("an empty suffix", vec![put(keys::element_key(1, 0, b""), b"x".to_vec())], vec!["a list record whose suffix [] is not an eight-byte position".to_string()]),
        (
            "a record in another part",
            vec![put(keys::element_key(1, 1, &MIDDLE.to_be_bytes()), b"x".to_vec())],
            vec!["a record in part 0x01, which a list does not have".to_string()],
        ),
        (
            "a tail that is too high",
            vec![put(b"l".to_vec(), list_header(1, MIDDLE, MIDDLE + 6))],
            vec![format!("1 list items are missing: positions {} up to but not including {}", at(MIDDLE + 5), at(MIDDLE + 6)), "the header counts 6 items but 5 item records exist".to_string()],
        ),
        (
            "a tail that is too low",
            vec![put(b"l".to_vec(), list_header(1, MIDDLE, MIDDLE + 4))],
            vec![format!("a list item at position {}, outside", at(MIDDLE + 4))],
        ),
        (
            "a head that is too low",
            vec![put(b"l".to_vec(), list_header(1, MIDDLE - 2, MIDDLE + 5))],
            vec![format!("2 list items are missing: positions {} up to but not including {}", at(MIDDLE - 2), at(MIDDLE)), "the header counts 7 items but 5 item records exist".to_string()],
        ),
        (
            "a head that is too high",
            vec![put(b"l".to_vec(), list_header(1, MIDDLE + 1, MIDDLE + 5))],
            vec![format!("a list item at position {}, outside", at(MIDDLE))],
        ),
        (
            "positions that are all shifted",
            vec![put(b"l".to_vec(), list_header(1, MIDDLE + 100, MIDDLE + 105))],
            vec![format!("5 list items are missing: positions {} up to but not including {}", at(MIDDLE + 100), at(MIDDLE + 105)), "outside the header's positions".to_string(), "the header counts 5 items but 0 item records exist".to_string()],
        ),
        (
            "a header of another collection's items",
            vec![put(b"l".to_vec(), list_header(2, MIDDLE, MIDDLE + 5))],
            vec!["share collection ID 2".to_string()],
        ),
        (
            "a list header over a set's count",
            vec![put(b"l".to_vec(), hex("22 00  00 00 00 00 00 00 00 01  05"))],
            vec!["key \"l\": the per-element header does not decode".to_string()],
        ),
    ];
    for (name, damage, expected) in &cases {
        for step in damage {
            step(&raw);
        }
        let report = check::verify(&raw).unwrap();
        for expected in expected {
            assert!(report.problems.iter().any(|problem| problem.contains(expected.as_str())), "{}: expected {:?} among {:#?}", name, expected, report.problems);
        }
        // The other list is never blamed.
        assert!(report.problems.iter().all(|problem| !problem.contains("key \"other\"") || name.contains("another collection")), "{}: {:#?}", name, report.problems);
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
// Removing a whole list; the `Storage` methods; expiry
// ---------------------------------------------------------------------------

#[tokio::test]
async fn del_set_and_the_storage_methods_remove_every_record_of_a_per_element_list() {
    let db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    let storage: Arc<dyn Storage> = db.storage().clone();
    for key in ["a", "b", "c", "d"] {
        assert_eq!(db.run(rpush(key, &["1", "2", "3"])).await, Response::Integer(3));
    }
    assert_eq!(db.check().elements, 12);
    assert_eq!(db.cmd("DEL a").await, Response::Integer(1));
    assert_eq!(db.cmd("SET b text").await, Response::Ok);
    assert!(storage.delete("c").await.unwrap());
    storage.set("d", DataType::List(strings(&["only"]))).await.unwrap();
    assert_eq!(db.counters(), (4, 0, 4));
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (2, 0, 0));
    assert_eq!(items(&db.run(lrange("d", 0, -1)).await), ["only"]);

    // `Storage::set` stores a long list per element and `get` reads it
    // back in order; a short or empty one is inline.
    let numbers: Vec<String> = (0..500).map(|n| format!("n{}", n)).collect();
    storage.set("d", DataType::List(numbers.clone())).await.unwrap();
    assert_eq!(db.list("d"), Some(ListBody { cid: 5, head: MIDDLE, tail: MIDDLE + 500 }));
    assert_eq!(storage.get("d").await.unwrap(), Some(DataType::List(numbers.clone())));
    assert_eq!(items(&db.run(lrange("d", 250, 252)).await), numbers[250..=252]);
    assert_eq!(db.run(llen("d")).await, Response::Integer(500));
    assert_eq!(db.run(rpop("d")).await, text("n499"));
    storage.set("d", DataType::List(Vec::new())).await.unwrap();
    assert!(!db.is_per_element("d"));
    assert_eq!(storage.get("d").await.unwrap(), Some(DataType::List(Vec::new())));
    assert_eq!(db.cmd("TYPE d").await, text("list"));
    assert_eq!(db.counters(), (5, 0, 5));
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (2, 0, 0));
}

#[tokio::test]
async fn a_list_keeps_its_expiry_time_through_every_write_and_goes_when_it_has_passed() {
    // No command sets an expiry time yet: put an inline list with one into
    // the database. `21 01`, eight bytes of time (1000), two items.
    let mut db = Db::new(2, DEFAULT_INLINE_MAX_BYTES);
    db.raw(|raw| raw.put("l", hex("21 01  00 00 00 00 00 00 03 e8  02 01 61 01 62")).unwrap());
    db.clock.set(999);
    let header_of = |db: &mut Db| db.raw(|raw| raw.get("l").unwrap());
    let with_expiry = |head: u64, tail: u64| Some(per_element_record(ValueType::List, Some(1000), &PerElementBody::List(ListBody { cid: 1, head, tail })));

    // Converted, pushed at both ends and popped at both ends.
    assert_eq!(db.run(rpush("l", &["c"])).await, Response::Integer(3));
    assert_eq!(header_of(&mut db), with_expiry(MIDDLE, MIDDLE + 3));
    assert_eq!(db.run(lpush("l", &["z"])).await, Response::Integer(4));
    assert_eq!(db.run(rpush("l", &["d"])).await, Response::Integer(5));
    assert_eq!(header_of(&mut db), with_expiry(MIDDLE - 1, MIDDLE + 4));
    assert_eq!(db.run(lpop("l")).await, text("z"));
    assert_eq!(db.run(rpop("l")).await, text("d"));
    assert_eq!(header_of(&mut db), with_expiry(MIDDLE, MIDDLE + 3));
    assert_eq!(items(&db.run(lrange("l", 0, -1)).await), ["a", "b", "c"]);
    db.check();

    // Past its time the list is absent, and reads remove nothing.
    db.clock.set(1000);
    assert_eq!(db.run(lrange("l", 0, -1)).await, Response::Array(Vec::new()));
    assert_eq!(db.run(llen("l")).await, Response::Integer(0));
    assert_eq!(db.cmd("TYPE l").await, text("none"));
    assert_eq!(db.check().elements, 3);
    // A pop finds nothing and clears the records away.
    assert_eq!(db.run(lpop("l")).await, Response::Null);
    assert_eq!(db.counters().2, 1);
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));

    // A push over an expired per-element list starts a new list, with no
    // expiry time, and removes the old one in the same batch.
    db.clock.set(0);
    db.raw(|raw| {
        raw.put(keys::NEXT_CID_KEY, encode_next_cid(1025)).unwrap();
        plant_list(raw, "l", 9, MIDDLE, &["old1", "old2", "old3"]);
        raw.put("l", per_element_record(ValueType::List, Some(1000), &PerElementBody::List(ListBody { cid: 9, head: MIDDLE, tail: MIDDLE + 3 }))).unwrap();
    });
    assert_eq!(items(&db.run(lrange("l", 0, -1)).await), ["old1", "old2", "old3"]);
    db.clock.set(5000);
    assert_eq!(db.run(rpush("l", &["n1", "n2", "n3"])).await, Response::Integer(3));
    assert_eq!(db.list("l"), Some(ListBody { cid: 1025, head: MIDDLE, tail: MIDDLE + 3 }));
    assert_eq!(header_of(&mut db), Some(list_header(1025, MIDDLE, MIDDLE + 3)));
    db.clock.set(u64::MAX);
    assert_eq!(items(&db.run(lrange("l", 0, -1)).await), ["n1", "n2", "n3"]);
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (1, 3, 1));
}

// ---------------------------------------------------------------------------
// Readers beside writers
// ---------------------------------------------------------------------------

/// Tells the reader tasks to stop when it is dropped, so that they also
/// stop when the test fails: a task that is never told would keep the
/// runtime, and with it the test, from ending.
struct StopReaders(Arc<AtomicBool>);

impl Drop for StopReaders {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// The numbers of a window, which must be consecutive.
fn consecutive(window: &[String]) -> Vec<u64> {
    let numbers: Vec<u64> = window.iter().map(|item| item.parse().unwrap()).collect();
    assert!(numbers.windows(2).all(|pair| pair[1] == pair[0] + 1), "a window with a gap: {:?}", numbers);
    numbers
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lrange_beside_pops_and_pushes_never_returns_a_short_or_shifted_window() {
    // The list always holds 200 consecutive numbers: one task pops the
    // lowest from the head and pushes the next at the tail, over and over.
    // Readers take no lock. Whatever moment a read falls in, a window of
    // ten items is ten consecutive numbers, the first of them the list's
    // first where the window starts at index 0.
    const LEN: u64 = 200;
    let db = Arc::new(Db::new(4, DEFAULT_INLINE_MAX_BYTES));
    let first: Vec<String> = (0..LEN).map(|n| n.to_string()).collect();
    db.run(Request::RPush { key: "l".to_string(), values: first }).await;
    assert!(db.is_per_element("l"));
    let stop = Arc::new(AtomicBool::new(false));
    let _stop_readers = StopReaders(stop.clone());
    let mut readers = Vec::new();
    for reader in 0..3u64 {
        let (db, stop) = (db.clone(), stop.clone());
        readers.push(tokio::spawn(async move {
            let mut reads = 0u64;
            let mut lowest_seen = 0u64;
            while !stop.load(Ordering::Relaxed) {
                match (reads + reader) % 5 {
                    0 => {
                        let window = consecutive(&items(&db.run(lrange("l", 0, 9)).await));
                        assert_eq!(window.len(), 10, "a short window at the head: {:?}", window);
                        // The head only ever moves up.
                        assert!(window[0] >= lowest_seen, "the head went back: {:?} after {}", window, lowest_seen);
                        lowest_seen = window[0];
                    }
                    1 => {
                        let window = consecutive(&items(&db.run(lrange("l", -10, -1)).await));
                        assert_eq!(window.len(), 10, "a short window at the tail: {:?}", window);
                    }
                    2 => {
                        let window = consecutive(&items(&db.run(lrange("l", 95, 104)).await));
                        assert_eq!(window.len(), 10, "a short window in the middle: {:?}", window);
                    }
                    3 => {
                        let window = consecutive(&items(&db.run(lrange("l", 0, -1)).await));
                        assert!(window.len() as u64 == LEN || window.len() as u64 == LEN - 1, "{} items", window.len());
                    }
                    _ => {
                        let len = db.run(llen("l")).await;
                        assert!(len == Response::Integer(LEN as i64) || len == Response::Integer(LEN as i64 - 1), "{:?}", len);
                    }
                }
                reads += 1;
                tokio::task::yield_now().await;
            }
            reads
        }));
    }
    for round in 0..3000u64 {
        assert_eq!(db.run(lpop("l")).await, text(&round.to_string()));
        assert_eq!(db.run(rpush("l", &[&(LEN + round).to_string()])).await, Response::Integer(LEN as i64));
    }
    stop.store(true, Ordering::Relaxed);
    let mut reads = 0;
    for reader in readers {
        reads += reader.await.unwrap();
    }
    assert!(reads > 100, "the readers read only {} times", reads);
    assert_eq!(db.list("l").map(|body| body.tail - body.head), Some(LEN));
    db.check();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readers_see_a_whole_list_while_it_is_drained_converted_deleted_and_replaced() {
    // The writer takes the key through every state a list's key can be in.
    // A reader gets a run of consecutive numbers of some length, or the
    // WRONGTYPE error while the key holds text; never another error and
    // never a window with a hole.
    let db = Arc::new(Db::new(4, DEFAULT_INLINE_MAX_BYTES));
    let stop = Arc::new(AtomicBool::new(false));
    let _stop_readers = StopReaders(stop.clone());
    let mut readers = Vec::new();
    for reader in 0..3u64 {
        let (db, stop) = (db.clone(), stop.clone());
        readers.push(tokio::spawn(async move {
            let mut reads = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let request = match (reads + reader) % 4 {
                    0 => lrange("l", 0, -1),
                    1 => lrange("l", 2, 6),
                    2 => lrange("l", -4, -1),
                    _ => llen("l"),
                };
                match db.run(request.clone()).await {
                    Response::Error(message) => assert_eq!(message, WRONGTYPE, "{:?}", request),
                    Response::Integer(len) => assert!((0..=12).contains(&len), "{}", len),
                    reply => {
                        let window = consecutive(&items(&reply));
                        assert!(window.len() <= 12, "{:?}", window);
                    }
                }
                reads += 1;
                tokio::task::yield_now().await;
            }
            reads
        }));
    }
    for round in 0..150u64 {
        for n in 0..12u64 {
            let request = if round % 2 == 0 { rpush("l", &[&(1000 + n).to_string()]) } else { lpush("l", &[&(1000 - n).to_string()]) };
            assert_eq!(db.run(request).await, Response::Integer(n as i64 + 1), "round {}", round);
        }
        match round % 3 {
            0 => {
                for _ in 0..12 {
                    let request = if round % 2 == 0 { lpop("l") } else { rpop("l") };
                    assert!(matches!(db.run(request).await, Response::String(Some(_))));
                }
            }
            1 => assert_eq!(db.cmd("DEL l").await, Response::Integer(1)),
            _ => {
                assert_eq!(db.cmd("SET l text").await, Response::Ok);
                assert_eq!(db.cmd("DEL l").await, Response::Integer(1));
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
    assert_eq!(db.counters(), (150, 50, 100));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_pushes_and_pops_on_one_list_are_not_lost() {
    // As `concurrent_updates_to_one_key_are_not_lost` in the regression
    // tests, on a format-2 database where the list is stored per element:
    // every push of every task is in the list, each task's own in order.
    let db = Arc::new(Db::new(4, DEFAULT_INLINE_MAX_BYTES));
    let mut tasks = Vec::new();
    for task in 0..16u64 {
        let db = db.clone();
        tasks.push(tokio::spawn(async move {
            for n in 0..200u64 {
                db.run(Request::Incr { key: "counter".to_string() }).await;
                let value = format!("{}-{}", task, n);
                let request = if task % 2 == 0 { rpush("list", &[&value]) } else { lpush("list", &[&value]) };
                assert!(matches!(db.run(request).await, Response::Integer(_)));
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(db.cmd("GET counter").await, text("3200"));
    assert_eq!(db.run(llen("list")).await, Response::Integer(3200));
    let all = items(&db.run(lrange("list", 0, -1)).await);
    assert_eq!(all.len(), 3200);
    for task in 0..16u64 {
        let prefix = format!("{}-", task);
        let mut own: Vec<u64> = all.iter().filter_map(|item| item.strip_prefix(&prefix)).map(|n| n.parse().unwrap()).collect();
        if task % 2 == 1 {
            own.reverse();
        }
        assert_eq!(own, (0..200).collect::<Vec<u64>>(), "task {}", task);
    }
    db.check();

    // Poppers at both ends take every item exactly once.
    let mut poppers = Vec::new();
    for popper in 0..8u64 {
        let db = db.clone();
        poppers.push(tokio::spawn(async move {
            let mut taken = Vec::new();
            loop {
                let request = if popper % 2 == 0 { lpop("list") } else { rpop("list") };
                match db.run(request).await {
                    Response::String(Some(item)) => taken.push(item),
                    Response::Null => return taken,
                    other => panic!("a pop replied {:?}", other),
                }
            }
        }));
    }
    let mut taken = Vec::new();
    for popper in poppers {
        taken.extend(popper.await.unwrap());
    }
    taken.sort();
    let mut expected = all;
    expected.sort();
    assert_eq!(taken, expected);
    let report = db.check();
    assert_eq!((report.headers, report.elements, report.directory_records), (1, 0, 0));
}

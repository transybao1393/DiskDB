//! The cursor commands `HSCAN`, `SSCAN` and `ZSCAN` (`diskdb::scan`), on
//! storage format 1 and on both encodings of storage format 2.
//!
//! What is here:
//!
//! - a walk returns what one read of the collection returns, for every
//!   size, `COUNT` and encoding, and every call has `COUNT` elements;
//! - the replies of the three engines are identical, cursor included;
//! - the reply's shape, the argument errors and the refusal of the options
//!   the commands do not have;
//! - `MATCH`: a walk with a pattern returns the elements of the walk
//!   without it that match, with the same cursors;
//! - what a cursor means after the collection changed, was deleted,
//!   recreated, or when it is used on another key;
//! - a walk beside a task that adds and removes other elements;
//! - cursors across a close and reopen;
//! - a call on a per-element collection touches only its own records;
//! - members too long for a cursor;
//! - both wire protocols, the embedded API and the C parser's fallback;
//! - a measurement (`#[ignore]`).

use diskdb::clock::ManualClock;
use diskdb::commands::CommandExecutor;
use diskdb::config::SyncMode;
use diskdb::data_types::DataType;
use diskdb::protocol::{Request, Response};
use diskdb::scan::{cursor_after, MAX_CURSOR_DIGITS, MAX_CURSOR_MEMBER_BYTES};
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::v2::keys;
use diskdb::storage::Storage;
use diskdb::{Config, Database, Server};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::time::timeout;

const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";
const INVALID_CURSOR: &str = "Protocol error: Invalid cursor";
const INVALID_COUNT: &str = "Protocol error: Invalid count";
/// Reached only when something is broken.
const DEADLINE: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Databases
// ---------------------------------------------------------------------------

/// A storage format and, for format 2, the thresholds that decide which
/// encoding a collection gets.
#[derive(Clone, Copy, Debug)]
struct Setup {
    name: &'static str,
    format: u32,
    entries: usize,
    bytes: usize,
}

const FORMAT1: Setup = Setup { name: "format 1", format: 1, entries: 128, bytes: 4096 };
/// Format 2 with thresholds nothing here reaches: every collection inline.
const INLINE: Setup = Setup { name: "format 2, inline", format: 2, entries: 1 << 30, bytes: 1 << 30 };
/// Format 2 as shipped: inline up to 128 entries and 4096 bytes.
const DEFAULT: Setup = Setup { name: "format 2, default thresholds", format: 2, entries: 128, bytes: 4096 };
/// Format 2 with every collection stored per element.
const PER_ELEMENT: Setup = Setup { name: "format 2, per element", format: 2, entries: 0, bytes: 0 };

const SETUPS: [Setup; 4] = [FORMAT1, INLINE, DEFAULT, PER_ELEMENT];

struct Db {
    // Declared first so the database closes before its directory goes.
    open: Option<(Arc<RocksDBStorage>, CommandExecutor)>,
    setup: Setup,
    path: PathBuf,
    _dir: TempDir,
}

impl Db {
    fn new(setup: Setup) -> Db {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let mut db = Db { open: None, setup, path, _dir: dir };
        db.reopen();
        db
    }

    fn close(&mut self) {
        self.open = None;
    }

    fn reopen(&mut self) {
        self.close();
        let options = StorageOptions {
            new_database_format: self.setup.format,
            inline_max_entries: self.setup.entries,
            inline_max_bytes: self.setup.bytes,
            block_cache_bytes: 8 * 1024 * 1024,
            background_threads: 2,
            sync_mode: SyncMode::No,
            ..StorageOptions::default()
        };
        let storage = Arc::new(RocksDBStorage::with_options(&self.path, &options).unwrap());
        let executor = CommandExecutor::with_clock(storage.clone(), Arc::new(ManualClock::new(1_000)));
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
    async fn line(&self, line: &str) -> Response {
        match Request::parse(line) {
            Ok(request) => self.run(request).await,
            Err(e) => Response::Error(e.to_string()),
        }
    }

    /// For a format-2 database: the consistency checker finds nothing.
    fn check_clean(&self) {
        if let Some(report) = self.storage().check().unwrap() {
            assert!(report.is_clean(), "{:#?}", report.problems);
        }
    }

    /// For a format-2 database: the consistency checker finds nothing, and
    /// `key` is stored per element or not, as told.
    fn check(&self, key: &str, per_element: bool) {
        let Some(report) = self.storage().check().unwrap() else {
            return;
        };
        assert!(report.is_clean(), "{:#?}", report.problems);
        let found = report.collections.iter().any(|collection| collection.key == key.as_bytes());
        assert_eq!(found, per_element, "{}: is {:?} stored per element?", self.setup.name, key);
    }

    /// The collection ID of the per-element collection at `key`.
    fn cid(&self, key: &str) -> u64 {
        let report = self.storage().check().unwrap().expect("a format-2 database");
        report.collections.iter().find(|collection| collection.key == key.as_bytes()).expect("stored per element").body.cid()
    }
}

// ---------------------------------------------------------------------------
// The three kinds of collection
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Hash,
    Set,
    Zset,
}

const KINDS: [Kind; 3] = [Kind::Hash, Kind::Set, Kind::Zset];

/// The value a test gives the hash field `member`.
fn value_of(member: &str) -> String {
    format!("v:{}", member)
}

/// The score a test gives the sorted-set member `member`: few distinct
/// values, some negative, some not whole.
fn score_of(member: &str) -> f64 {
    (member.bytes().map(u64::from).sum::<u64>() % 23) as f64 / 2.0 - 4.0
}

impl Kind {
    fn command(self) -> &'static str {
        match self {
            Kind::Hash => "HSCAN",
            Kind::Set => "SSCAN",
            Kind::Zset => "ZSCAN",
        }
    }

    /// Reply items per element.
    fn width(self) -> usize {
        match self {
            Kind::Set => 1,
            Kind::Hash | Kind::Zset => 2,
        }
    }

    fn scan(self, key: &str, cursor: &str, count: Option<usize>) -> Request {
        let (key, cursor) = (key.to_string(), cursor.to_string());
        match self {
            Kind::Hash => Request::HScan { key, cursor, count, pattern: None },
            Kind::Set => Request::SScan { key, cursor, count, pattern: None },
            Kind::Zset => Request::ZScan { key, cursor, count, pattern: None },
        }
    }

    /// The requests that add `members`, a hundred to a command at most.
    fn add(self, key: &str, members: &[String]) -> Vec<Request> {
        let key = || key.to_string();
        match self {
            Kind::Hash => members
                .iter()
                .map(|member| Request::HSet { key: key(), field: member.clone(), value: value_of(member) })
                .collect(),
            Kind::Set => members.chunks(100).map(|chunk| Request::SAdd { key: key(), members: chunk.to_vec() }).collect(),
            Kind::Zset => members
                .chunks(100)
                .map(|chunk| Request::ZAdd {
                    key: key(),
                    members: chunk.iter().map(|member| (score_of(member), member.clone())).collect(),
                })
                .collect(),
        }
    }

    fn remove(self, key: &str, members: &[String]) -> Request {
        let (key, members) = (key.to_string(), members.to_vec());
        match self {
            Kind::Hash => Request::HDel { key, fields: members },
            Kind::Set => Request::SRem { key, members },
            Kind::Zset => Request::ZRem { key, members },
        }
    }

    /// The items a complete walk returns for a collection of `members` made
    /// with [`Kind::add`]: in ascending member order, each with its value
    /// or score.
    fn expected(self, members: &[String]) -> Vec<String> {
        let sorted: BTreeSet<&String> = members.iter().collect();
        let mut items = Vec::new();
        for member in sorted {
            items.push(member.clone());
            match self {
                Kind::Hash => items.push(value_of(member)),
                Kind::Zset => items.push(score_of(member).to_string()),
                Kind::Set => {}
            }
        }
        items
    }

    /// The whole collection read at once, in the order a walk returns it.
    async fn read_whole(self, db: &Db, key: &str) -> Vec<String> {
        let key = key.to_string();
        let reply = match self {
            Kind::Hash => db.run(Request::HGetAll { key }).await,
            Kind::Set => db.run(Request::SMembers { key }).await,
            Kind::Zset => db.run(Request::ZRange { key, start: 0, stop: -1, with_scores: true }).await,
        };
        let items = strings_of(&reply);
        let mut elements: Vec<&[String]> = items.chunks(self.width()).collect();
        elements.sort();
        elements.concat()
    }
}

async fn fill(db: &Db, kind: Kind, key: &str, members: &[String]) {
    for request in kind.add(key, members) {
        match db.run(request).await {
            Response::Integer(_) => {}
            other => panic!("{}: adding to {:?} replied {:?}", db.setup.name, key, other),
        }
    }
}

// ---------------------------------------------------------------------------
// Replies
// ---------------------------------------------------------------------------

fn zadd(key: &str, members: &[(f64, &str)]) -> Request {
    Request::ZAdd { key: key.to_string(), members: members.iter().map(|(score, member)| (*score, member.to_string())).collect() }
}

fn text(value: &str) -> Response {
    Response::String(Some(value.to_string()))
}

fn error(message: &str) -> Response {
    Response::Error(message.to_string())
}

/// The reply of a cursor command.
fn page(cursor: &str, items: &[&str]) -> Response {
    Response::Array(vec![text(cursor), Response::Array(items.iter().map(|item| text(item)).collect())])
}

fn strings_of(reply: &Response) -> Vec<String> {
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

/// The cursor and the flat items of a cursor command's reply.
fn parts(reply: &Response) -> (String, Vec<String>) {
    match reply {
        Response::Array(parts) if parts.len() == 2 => match &parts[0] {
            Response::String(Some(cursor)) => (cursor.clone(), strings_of(&parts[1])),
            other => panic!("expected a cursor, got {:?}", other),
        },
        other => panic!("expected [cursor, [elements]], got {:?}", other),
    }
}

/// A complete walk from cursor 0: every item returned, and the number of
/// elements of each call. Panics if the walk does not end.
async fn walk(db: &Db, kind: Kind, key: &str, count: Option<usize>) -> (Vec<String>, Vec<usize>) {
    walk_from(db, kind, key, "0", count).await
}

async fn walk_from(db: &Db, kind: Kind, key: &str, start: &str, count: Option<usize>) -> (Vec<String>, Vec<usize>) {
    let mut items = Vec::new();
    let mut calls = Vec::new();
    let mut cursor = start.to_string();
    loop {
        let (next, page) = parts(&db.run(kind.scan(key, &cursor, count)).await);
        assert!(page.len().is_multiple_of(kind.width()), "{:?}", page);
        calls.push(page.len() / kind.width());
        if let Some(last) = page.chunks(kind.width()).last() {
            if next != "0" {
                assert_eq!(next, cursor_after(last[0].as_bytes()), "the cursor names the last element returned");
            }
        }
        items.extend(page);
        assert!(calls.len() <= 1_000_000, "the walk does not end");
        if next == "0" {
            return (items, calls);
        }
        assert_ne!(next, cursor, "the cursor did not move");
        cursor = next;
    }
}

/// Member names that sort in an order unlike the one they are made in, and
/// that include the awkward ones: empty, a NUL, a prefix of another.
fn members(count: usize) -> Vec<String> {
    let special = ["", "\0", "\0\0", " ", "a", "a\0", "aa", "ab", "é", "日本語", "\u{10FFFF}", "COUNT", "MATCH", "0", "1"];
    let mut members: Vec<String> = special.iter().take(count).map(|member| member.to_string()).collect();
    let mut n = 0u64;
    while members.len() < count {
        // A multiplicative hash, so that insertion order is not sorted order.
        let scrambled = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40;
        members.push(format!("m{:07}-{}", scrambled, n));
        n += 1;
    }
    members
}

// ---------------------------------------------------------------------------
// Walks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_walk_returns_each_element_once_in_calls_of_count_elements() {
    for setup in SETUPS {
        let db = Db::new(setup);
        for kind in KINDS {
            for size in [0usize, 1, 2, 9, 10, 11, 128, 129, 700] {
                let key = format!("{:?}{}", kind, size);
                let members = members(size);
                fill(&db, kind, &key, &members).await;
                let expected = kind.expected(&members);
                assert_eq!(kind.read_whole(&db, &key).await, expected, "{}: {} of {}", setup.name, kind.command(), size);
                for count in [None, Some(1), Some(2), Some(3), Some(10), Some(100), Some(128), Some(129), Some(10_000)] {
                    let what = format!("{}: {} of {} elements, COUNT {:?}", setup.name, kind.command(), size, count);
                    let (items, calls) = walk(&db, kind, &key, count).await;
                    assert_eq!(items, expected, "{}", what);
                    // Every call but the last is exactly COUNT elements, and
                    // the last is not empty unless the collection is.
                    let limit = count.unwrap_or(10);
                    assert_eq!(calls.len(), size.div_ceil(limit).max(1), "{}: {:?}", what, calls);
                    assert!(calls[..calls.len() - 1].iter().all(|&returned| returned == limit), "{}: {:?}", what, calls);
                    assert_eq!(calls.iter().sum::<usize>(), size, "{}", what);
                }
                // Which encoding the default thresholds give depends on
                // the bytes too; the other two setups leave no doubt.
                match setup.name {
                    "format 2, inline" => db.check(&key, false),
                    "format 2, per element" => db.check(&key, size > 0),
                    _ => db.check_clean(),
                }
            }
        }
    }
}

/// Format 1, inline and per-element storage give the same reply to the same
/// call, cursor included, from every position: after each member, between
/// members, before the first and after the last.
#[tokio::test]
async fn every_engine_gives_the_same_reply_to_the_same_call() {
    let dbs: Vec<Db> = SETUPS.iter().map(|&setup| Db::new(setup)).collect();
    for kind in KINDS {
        let key = format!("{:?}", kind);
        let members = members(150);
        for db in &dbs {
            fill(db, kind, &key, &members).await;
        }
        let mut cursors = vec!["0".to_string()];
        for member in &members {
            cursors.push(cursor_after(member.as_bytes()));
            // A position no member is at.
            cursors.push(cursor_after(format!("{}!", member).as_bytes()));
        }
        cursors.push(cursor_after(&[0xff; 40]));
        let mut replies = 0;
        for cursor in &cursors {
            for count in [None, Some(1), Some(7), Some(149), Some(150), Some(151)] {
                let request = kind.scan(&key, cursor, count);
                let first = dbs[0].run(request.clone()).await;
                parts(&first);
                for db in &dbs[1..] {
                    assert_eq!(db.run(request.clone()).await, first, "{} against {}: {:?}", db.setup.name, dbs[0].setup.name, request);
                }
                replies += 1;
            }
        }
        assert_eq!(replies, 302 * 6);
        dbs[2].check(&key, true);
        dbs[1].check(&key, false);
    }
}

#[tokio::test]
async fn the_reply_is_the_cursor_and_then_the_elements_in_an_array_of_their_own() {
    for setup in SETUPS {
        let db = Db::new(setup);
        let what = setup.name;
        assert_eq!(db.line("HSET h b 2").await, Response::Integer(1));
        assert_eq!(db.line("HSET h a 1").await, Response::Integer(1));
        assert_eq!(db.line("HSET h c 3").await, Response::Integer(1));
        assert_eq!(db.line("SADD s y x z").await, Response::Integer(3));
        let scores = [(1.5, "b"), (f64::NEG_INFINITY, "a"), (0.0, "c"), (-0.0, "d"), (f64::INFINITY, "e")];
        assert_eq!(db.run(zadd("z", &scores)).await, Response::Integer(5));
        assert_eq!(db.line("SET str text").await, Response::Ok);

        // Fields with their values, members alone, members with their
        // scores as ZSCORE prints them; in member order, not score order.
        assert_eq!(db.line("HSCAN h 0").await, page("0", &["a", "1", "b", "2", "c", "3"]), "{}", what);
        assert_eq!(db.line("SSCAN s 0").await, page("0", &["x", "y", "z"]), "{}", what);
        assert_eq!(
            db.line("ZSCAN z 0").await,
            page("0", &["a", "-inf", "b", "1.5", "c", "0", "d", "0", "e", "inf"]),
            "{}",
            what
        );
        for member in ["a", "b", "c", "d", "e"] {
            let (_, items) = parts(&db.line("ZSCAN z 0").await);
            let at = items.iter().position(|item| item == member).unwrap();
            assert_eq!(db.line(&format!("ZSCORE z {}", member)).await, text(&items[at + 1]), "{}", what);
        }

        // The cursor is a decimal number: 0x0162 after "b".
        assert_eq!(cursor_after(b"b"), "354");
        assert_eq!(db.line("HSCAN h 0 COUNT 2").await, page("354", &["a", "1", "b", "2"]), "{}", what);
        assert_eq!(db.line("HSCAN h 354 COUNT 2").await, page("0", &["c", "3"]), "{}", what);
        assert_eq!(db.line("SSCAN s 0 COUNT 1").await, page(&cursor_after(b"x"), &["x"]), "{}", what);
        assert_eq!(db.line("ZSCAN z 354 count 1").await, page(&cursor_after(b"c"), &["c", "0"]), "{}", what);
        // The last element ends the walk at once: no empty call follows.
        assert_eq!(db.line("SSCAN s 0 COUNT 3").await, page("0", &["x", "y", "z"]), "{}", what);
        // The command name and COUNT in any case; the last COUNT counts.
        assert_eq!(db.line("sscan s 0 cOuNt 1 COUNT 2").await, page(&cursor_after(b"y"), &["x", "y"]), "{}", what);

        // No key: a finished walk of nothing.
        for command in ["HSCAN", "SSCAN", "ZSCAN"] {
            assert_eq!(db.line(&format!("{} nothing 0", command)).await, page("0", &[]), "{}", what);
            assert_eq!(db.line(&format!("{} nothing 354 COUNT 5", command)).await, page("0", &[]), "{}", what);
        }
        // Another type.
        for (command, keys) in [("HSCAN", ["s", "z", "str"]), ("SSCAN", ["h", "z", "str"]), ("ZSCAN", ["h", "s", "str"])] {
            for key in keys {
                assert_eq!(db.line(&format!("{} {} 0", command, key)).await, error(WRONGTYPE), "{}: {} {}", what, command, key);
            }
        }
        // A reserved key, as every command refuses it.
        let reserved = db.run(Request::Get { key: "\0reserved".to_string() }).await;
        assert!(matches!(&reserved, Response::Error(message) if message.starts_with("Invalid key")), "{:?}", reserved);
        for kind in KINDS {
            assert_eq!(db.run(kind.scan("\0reserved", "0", None)).await, reserved, "{}", what);
        }
    }
}

#[tokio::test]
async fn bad_arguments_are_refused_before_the_key_is_looked_at() {
    for setup in SETUPS {
        let db = Db::new(setup);
        let what = setup.name;
        fill(&db, Kind::Hash, "h", &members(20)).await;
        assert_eq!(db.line("SET str text").await, Response::Ok);

        for command in ["HSCAN", "SSCAN", "ZSCAN"] {
            // The key holds a hash, a string or nothing: the argument error
            // comes first, as for XRANGE's bounds.
            for key in ["h", "str", "nothing"] {
                let long = "7".repeat(MAX_CURSOR_DIGITS + 1);
                for cursor in ["00", "-1", "+1", "abc", "1626f62", "2", "255", "0x1", "18446744073709551615", long.as_str()] {
                    assert_eq!(db.line(&format!("{} {} {}", command, key, cursor)).await, error(INVALID_CURSOR), "{}: {:?}", what, cursor);
                }
                for count in ["0", "10001", "-1", "ten", "1.5", "18446744073709551616", ""] {
                    let line = format!("{} {} 0 COUNT {}", command, key, count);
                    let expected = if count.is_empty() {
                        error(&format!("Protocol error: {} COUNT requires a number", command))
                    } else {
                        error(INVALID_COUNT)
                    };
                    assert_eq!(db.line(&line).await, expected, "{}: {:?}", what, line);
                }
                // The cursor is checked before the count.
                assert_eq!(db.line(&format!("{} {} x COUNT 0", command, key)).await, error(INVALID_CURSOR), "{}", what);
                // The limits themselves are accepted.
                for count in [1, 10_000] {
                    let reply = db.line(&format!("{} {} 0 COUNT {}", command, key, count)).await;
                    assert!(!matches!(&reply, Response::Error(message) if message.contains("Invalid")), "{:?}", reply);
                }

                // MATCH is taken in any case and in any place, and needs a
                // pattern.
                for line in [
                    format!("{} {} 0 MATCH *", command, key),
                    format!("{} {} 0 match user:*", command, key),
                    format!("{} {} 0 MATCH * COUNT 10", command, key),
                    format!("{} {} 0 COUNT 10 MATCH *", command, key),
                    format!("{} {} 0 MATCH a MATCH b", command, key),
                    format!("{} {} 0 MATCH COUNT", command, key),
                ] {
                    let reply = db.line(&line).await;
                    assert!(!matches!(&reply, Response::Error(message) if message.starts_with("Protocol")), "{}: {:?}: {:?}", what, line, reply);
                }
                assert_eq!(
                    db.line(&format!("{} {} 0 MATCH", command, key)).await,
                    error(&format!("Protocol error: {} MATCH requires a pattern", command)),
                    "{}",
                    what
                );
                // The cursor and the count are checked with a pattern too.
                assert_eq!(db.line(&format!("{} {} x MATCH *", command, key)).await, error(INVALID_CURSOR), "{}", what);
                assert_eq!(db.line(&format!("{} {} 0 MATCH * COUNT 0", command, key)).await, error(INVALID_COUNT), "{}", what);
                // Everything that is neither MATCH nor COUNT is refused by
                // name: nothing is silently ignored.
                for option in ["NOVALUES", "NOSCORES", "TYPE", "5", "COUNTS", "MATCHES"] {
                    let line = format!("{} {} 0 {}", command, key, option);
                    let expected = error(&format!(
                        "Protocol error: {} does not support the {} option; only MATCH and COUNT are supported",
                        command, option
                    ));
                    assert_eq!(db.line(&line).await, expected, "{}: {:?}", what, line);
                }
            }
            for line in [command.to_string(), format!("{} h", command)] {
                let expected = error(&format!(
                    "Protocol error: {} requires a key, a cursor and optionally MATCH pattern and COUNT n",
                    command
                ));
                assert_eq!(db.line(&line).await, expected, "{}: {:?}", what, line);
            }
        }

        // A request that no parser checked (the embedded API) gets the same
        // errors, with the same text.
        for kind in KINDS {
            for key in ["h", "str", "nothing", "\0reserved"] {
                assert_eq!(db.run(kind.scan(key, "abc", None)).await, error(INVALID_CURSOR), "{}", what);
                assert_eq!(db.run(kind.scan(key, "", Some(5))).await, error(INVALID_CURSOR), "{}", what);
                assert_eq!(db.run(kind.scan(key, "0", Some(0))).await, error(INVALID_COUNT), "{}", what);
                assert_eq!(db.run(kind.scan(key, "0", Some(10_001))).await, error(INVALID_COUNT), "{}", what);
                assert_eq!(db.run(kind.scan(key, "0", Some(usize::MAX))).await, error(INVALID_COUNT), "{}", what);
            }
        }
        // Nothing above changed anything.
        assert_eq!(walk(&db, Kind::Hash, "h", Some(3)).await.0, Kind::Hash.expected(&members(20)), "{}", what);
    }
}

/// A walk with `MATCH` goes over the same elements with the same cursors
/// as the walk without, and returns those of them that match: `COUNT`
/// bounds what a call looks at, not what it returns.
#[tokio::test]
async fn a_pattern_filters_the_elements_of_each_call() {
    let mut names = members(400);
    names.extend(["a*", "a?c", "[x]", "back\\slash", "sp ace"].map(String::from));
    let patterns =
        ["*", "m*", "*7", "*1*", "m00000?", "m0000[0-4]?", "[^m]*", "a\\*", "a?c", "\\[x\\]", "", "nothing*", "*\\\\*", "日*", "??"];
    for setup in SETUPS {
        let db = Db::new(setup);
        for kind in KINDS {
            let key = format!("{:?}", kind);
            fill(&db, kind, &key, &names).await;
            for count in [1, 7, 100, 10_000] {
                // The walk without a pattern, call by call.
                let mut plain: Vec<(String, String, Vec<String>)> = Vec::new();
                let mut cursor = "0".to_string();
                loop {
                    let (next, items) = parts(&db.run(kind.scan(&key, &cursor, Some(count))).await);
                    plain.push((cursor.clone(), next.clone(), items));
                    if next == "0" {
                        break;
                    }
                    cursor = next;
                }
                for pattern in patterns {
                    let mut returned = 0;
                    for (cursor, next, items) in &plain {
                        let request = match kind {
                            Kind::Hash => Request::HScan {
                                key: key.clone(),
                                cursor: cursor.clone(),
                                count: Some(count),
                                pattern: Some(pattern.to_string()),
                            },
                            Kind::Set => Request::SScan {
                                key: key.clone(),
                                cursor: cursor.clone(),
                                count: Some(count),
                                pattern: Some(pattern.to_string()),
                            },
                            Kind::Zset => Request::ZScan {
                                key: key.clone(),
                                cursor: cursor.clone(),
                                count: Some(count),
                                pattern: Some(pattern.to_string()),
                            },
                        };
                        let (matched_next, matched) = parts(&db.run(request).await);
                        let expected: Vec<String> = items
                            .chunks(kind.width())
                            .filter(|element| diskdb::glob::matches(pattern.as_bytes(), element[0].as_bytes()))
                            .flatten()
                            .cloned()
                            .collect();
                        assert_eq!(
                            (&matched_next, &matched),
                            (next, &expected),
                            "{}: {:?} MATCH {:?} COUNT {} at {}",
                            setup.name,
                            kind,
                            pattern,
                            count,
                            cursor
                        );
                        returned += matched.len() / kind.width();
                    }
                    let wanted = names.iter().filter(|name| diskdb::glob::matches(pattern.as_bytes(), name.as_bytes())).count();
                    assert_eq!(returned, wanted, "{}: {:?} MATCH {:?} COUNT {}", setup.name, kind, pattern, count);
                }
            }
        }
    }
}

#[test]
fn requests_print_as_the_command_that_makes_them() {
    for (line, shown) in [
        ("HSCAN h 0", "HSCAN h 0"),
        ("sscan s 354 count 7", "SSCAN s 354 COUNT 7"),
        ("ZSCAN z 0 COUNT 1 COUNT 10000", "ZSCAN z 0 COUNT 10000"),
        ("hscan h 0 match user:*", "HSCAN h 0 MATCH user:*"),
        ("SSCAN s 354 count 7 match [a-c]?", "SSCAN s 354 MATCH [a-c]? COUNT 7"),
    ] {
        let request = Request::parse(line).unwrap();
        assert_eq!(request.to_string(), shown);
        assert_eq!(Request::parse(&request.to_string()).unwrap().to_string(), shown);
        // The Rust parser, whichever parser `Request::parse` uses.
        assert_eq!(Request::parse_rust(line).unwrap().to_string(), shown);
    }
    let from_resp = Request::from_resp_args(vec![b"hscan".to_vec(), b"a key".to_vec(), b"0".to_vec(), b"COUNT".to_vec(), b"5".to_vec()]).unwrap();
    assert!(matches!(&from_resp, Request::HScan { key, cursor, count: Some(5), .. } if key == "a key" && cursor == "0"), "{:?}", from_resp);
}

/// With the C parser compiled in, a line goes to it first; it has no entry
/// for the cursor commands, so their lines must reach the Rust parser.
#[cfg(feature = "c_parser")]
#[test]
fn the_c_parser_path_parses_the_cursor_commands() {
    use diskdb::ffi::parser::parse_request_fast;
    for (line, shown) in [
        ("HSCAN h 0", "HSCAN h 0"),
        ("hscan h 354 count 7", "HSCAN h 354 COUNT 7"),
        ("SSCAN s 0 COUNT 10000", "SSCAN s 0 COUNT 10000"),
        ("  zscan   z   23228258  ", "ZSCAN z 23228258"),
    ] {
        assert_eq!(parse_request_fast(line).unwrap().to_string(), shown);
        assert_eq!(Request::parse(line).unwrap().to_string(), shown);
    }
    assert_eq!(parse_request_fast("HSCAN h 0 MATCH a* COUNT 3").unwrap().to_string(), "HSCAN h 0 MATCH a* COUNT 3");
    for line in ["HSCAN h 0 MATCH", "HSCAN h 0 NOVALUES", "SSCAN s x", "ZSCAN z 0 COUNT 0", "HSCAN h"] {
        assert_eq!(
            parse_request_fast(line).unwrap_err().to_string(),
            Request::parse_rust(line).unwrap_err().to_string(),
            "{:?}",
            line
        );
    }
    // The commands the C parser does know still go through it.
    assert_eq!(parse_request_fast("HGETALL h").unwrap().to_string(), "HGETALL h");
}

// ---------------------------------------------------------------------------
// What a cursor means when the collection changes
// ---------------------------------------------------------------------------

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// The members among `items`, without their values or scores.
fn members_in(kind: Kind, items: &[String]) -> Vec<String> {
    items.iter().step_by(kind.width()).cloned().collect()
}

#[tokio::test]
async fn a_cursor_is_a_place_in_the_order_of_members_and_nothing_else() {
    for setup in SETUPS {
        for kind in KINDS {
            let db = Db::new(setup);
            let what = format!("{}: {}", setup.name, kind.command());
            let scan = |key: &str, cursor: &str, count: usize| kind.scan(key, cursor, Some(count));
            fill(&db, kind, "k", &names(&["b", "d", "f", "h", "j"])).await;

            // Two elements in: the cursor is after "d".
            let (cursor, items) = parts(&db.run(scan("k", "0", 2)).await);
            assert_eq!((cursor.as_str(), members_in(kind, &items)), (cursor_after(b"d").as_str(), names(&["b", "d"])), "{}", what);

            // The element the cursor names is removed, one before it and
            // two after it are added, one after it is removed: the walk goes
            // on with what is after "d" now.
            db.run(kind.remove("k", &names(&["d", "h"]))).await;
            fill(&db, kind, "k", &names(&["a", "c", "e", "z"])).await;
            let (rest, _) = walk_from(&db, kind, "k", &cursor, Some(2)).await;
            assert_eq!(members_in(kind, &rest), names(&["e", "f", "j", "z"]), "{}", what);

            // The same cursor, used again, gives the same answer: nothing
            // is consumed.
            let (again, _) = walk_from(&db, kind, "k", &cursor, Some(100)).await;
            assert_eq!(again, rest, "{}", what);

            // On another key it is the same place in that key's collection:
            // never an element of the first.
            fill(&db, kind, "other", &names(&["a1", "d", "d1", "x"])).await;
            let (elsewhere, _) = walk_from(&db, kind, "other", &cursor, Some(1)).await;
            assert_eq!(members_in(kind, &elsewhere), names(&["d1", "x"]), "{}", what);

            // The key is deleted: a finished walk of nothing.
            assert_eq!(db.run(Request::Del { keys: vec!["k".to_string()] }).await, Response::Integer(1));
            assert_eq!(db.run(scan("k", &cursor, 2)).await, page("0", &[]), "{}", what);
            // And made again with other members: the walk continues there.
            fill(&db, kind, "k", &names(&["c", "d", "da", "y"])).await;
            let (recreated, _) = walk_from(&db, kind, "k", &cursor, Some(1)).await;
            assert_eq!(members_in(kind, &recreated), names(&["da", "y"]), "{}", what);

            // Made again as another type: the type error, as for cursor 0.
            assert_eq!(db.run(Request::Set { key: "k".to_string(), value: "text".to_string() }).await, Response::Ok);
            assert_eq!(db.run(scan("k", &cursor, 2)).await, error(WRONGTYPE), "{}", what);
            for other in KINDS.iter().filter(|other| **other != kind) {
                assert_eq!(db.run(other.scan("other", &cursor, Some(2))).await, error(WRONGTYPE), "{}", what);
            }

            // A cursor past everything, and one before everything.
            assert_eq!(db.run(scan("other", &cursor_after(b"x"), 5)).await, page("0", &[]), "{}", what);
            assert_eq!(db.run(scan("other", &cursor_after(&[0xff; 100]), 5)).await, page("0", &[]), "{}", what);
            let (all, _) = walk_from(&db, kind, "other", &cursor_after(b""), Some(3)).await;
            assert_eq!(members_in(kind, &all), names(&["a1", "d", "d1", "x"]), "{}", what);
        }
    }
}

/// A value or score that changes during a walk is returned as it is when
/// its element is reached.
#[tokio::test]
async fn a_walk_sees_the_values_of_the_moment() {
    for setup in SETUPS {
        let db = Db::new(setup);
        let what = setup.name;
        db.line("HSET h a 1").await;
        db.line("HSET h b 2").await;
        db.line("HSET h c 3").await;
        db.run(zadd("z", &[(1.0, "a"), (2.0, "b"), (3.0, "c")])).await;
        let after_a = cursor_after(b"a");
        assert_eq!(db.line("HSCAN h 0 COUNT 1").await, page(&after_a, &["a", "1"]), "{}", what);
        assert_eq!(db.line("ZSCAN z 0 COUNT 1").await, page(&after_a, &["a", "1"]), "{}", what);
        db.line("HSET h a changed").await;
        db.line("HSET h c changed").await;
        // A new score moves "c" in ZRANGE's order, not in the walk's.
        db.run(zadd("z", &[(-5.0, "c"), (9.0, "a")])).await;
        assert_eq!(db.line(&format!("HSCAN h {} COUNT 5", after_a)).await, page("0", &["b", "2", "c", "changed"]), "{}", what);
        assert_eq!(db.line(&format!("ZSCAN z {} COUNT 5", after_a)).await, page("0", &["b", "2", "c", "-5"]), "{}", what);
    }
}

/// A per-element collection that is emptied and made again is inline; one
/// that grows becomes per-element. A cursor taken before means the same
/// after.
#[tokio::test]
async fn a_cursor_outlives_a_change_of_encoding() {
    for kind in KINDS {
        let db = Db::new(Setup { name: "format 2, four entries inline", format: 2, entries: 4, bytes: 4096 });
        let what = kind.command();
        let all: Vec<String> = (0..12).map(|n| format!("m{:02}", n)).collect();
        fill(&db, kind, "k", &all[..3]).await;
        db.check("k", false);
        let (cursor, items) = parts(&db.run(kind.scan("k", "0", Some(2))).await);
        assert_eq!(members_in(kind, &items), all[..2], "{}", what);

        // Inline to per-element.
        fill(&db, kind, "k", &all[3..]).await;
        db.check("k", true);
        let (rest, calls) = walk_from(&db, kind, "k", &cursor, Some(4)).await;
        assert_eq!(members_in(kind, &rest), all[2..], "{}", what);
        assert_eq!(calls, vec![4, 4, 2], "{}", what);

        // Emptied, then two members again: inline.
        let (cursor, _) = parts(&db.run(kind.scan("k", "0", Some(5))).await);
        assert_eq!(cursor, cursor_after(b"m04"));
        db.run(kind.remove("k", &all)).await;
        assert_eq!(db.run(kind.scan("k", &cursor, Some(5))).await, page("0", &[]), "{}", what);
        fill(&db, kind, "k", &names(&["m03", "m07"])).await;
        db.check("k", false);
        let (rest, _) = walk_from(&db, kind, "k", &cursor, Some(5)).await;
        assert_eq!(members_in(kind, &rest), names(&["m07"]), "{}", what);
    }
}

#[tokio::test]
async fn a_walk_continues_after_the_database_is_closed_and_opened_again() {
    for setup in SETUPS {
        let mut db = Db::new(setup);
        for kind in KINDS {
            fill(&db, kind, &format!("{:?}", kind), &members(300)).await;
        }
        // Each walk gets halfway.
        let mut halfway = Vec::new();
        for kind in KINDS {
            let key = format!("{:?}", kind);
            let mut cursor = "0".to_string();
            let mut items = Vec::new();
            for _ in 0..7 {
                let (next, page) = parts(&db.run(kind.scan(&key, &cursor, Some(20))).await);
                items.extend(page);
                cursor = next;
            }
            assert_ne!(cursor, "0");
            halfway.push((kind, key, cursor, items));
        }
        db.reopen();
        // Format 2 again with other thresholds: they are not part of the
        // format, and not part of a cursor.
        if setup.format == 2 {
            db.setup.entries = 50;
            db.setup.bytes = 1 << 20;
            db.reopen();
        }
        for (kind, key, cursor, mut items) in halfway {
            let (rest, calls) = walk_from(&db, kind, &key, &cursor, Some(20)).await;
            assert_eq!(calls.len(), 8, "{}: {}", setup.name, kind.command());
            items.extend(rest);
            assert_eq!(items, kind.expected(&members(300)), "{}: {}", setup.name, kind.command());
        }
    }
}

// ---------------------------------------------------------------------------
// A walk beside writers
// ---------------------------------------------------------------------------

/// Sets the flag when dropped, so that a panic in the walking task stops
/// the writing task and the test fails instead of hanging.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// While one task walks a collection over and over, another adds and
/// removes elements that sort between, before and after the ones that stay,
/// and rewrites the values and scores of those. Every walk must end and
/// return each staying element exactly once, in ascending order, and no
/// element twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_walk_beside_a_writer_returns_every_element_that_stays_exactly_once() {
    // Format 1; format 2 starting inline and crossing to per-element under
    // the walk; format 2 per element from the start.
    for (setup, staying) in [(FORMAT1, 300usize), (DEFAULT, 100), (PER_ELEMENT, 300)] {
        for kind in KINDS {
            let what = format!("{}: {}", setup.name, kind.command());
            let db = Arc::new(Db::new(setup));
            let stable: Vec<String> = (0..staying).map(|n| format!("s{:04}", n)).collect();
            fill(&db, kind, "k", &stable).await;
            db.check("k", setup.entries < staying);
            // Coming and going: one right after each staying element, some
            // before them all, some after.
            let mut passing: Vec<String> = (0..staying).map(|n| format!("s{:04}x", n)).collect();
            passing.extend((0..20).map(|n| format!("a{:02}", n)));
            passing.extend((0..20).map(|n| format!("z{:02}", n)));

            let stop = Arc::new(AtomicBool::new(false));
            let writer_gone = Arc::new(AtomicBool::new(false));
            let writes = Arc::new(AtomicUsize::new(0));
            let writer = {
                let (db, stop, writes, passing, stable) = (db.clone(), stop.clone(), writes.clone(), passing.clone(), stable.clone());
                let gone = StopOnDrop(writer_gone.clone());
                tokio::spawn(async move {
                    let _gone = gone;
                    let mut present: HashSet<usize> = HashSet::new();
                    let mut state = 0x2545_F491_4F6C_DD1D_u64;
                    while !stop.load(Ordering::SeqCst) {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        let at = (state % passing.len() as u64) as usize;
                        let member = passing[at].clone();
                        if present.remove(&at) {
                            assert_eq!(db.run(kind.remove("k", &[member])).await, Response::Integer(1));
                        } else {
                            present.insert(at);
                            for request in kind.add("k", &[member]) {
                                assert_eq!(db.run(request).await, Response::Integer(1));
                            }
                        }
                        // Now and then a new value or score for an element
                        // that stays.
                        if state.is_multiple_of(5) {
                            let member = stable[(state >> 8) as usize % stable.len()].clone();
                            let request = match kind {
                                Kind::Hash => Request::HSet { key: "k".to_string(), field: member, value: format!("w{}", state) },
                                Kind::Zset => Request::ZAdd { key: "k".to_string(), members: vec![((state % 1000) as f64, member)] },
                                Kind::Set => Request::SIsMember { key: "k".to_string(), member },
                            };
                            db.run(request).await;
                        }
                        writes.fetch_add(1, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                    }
                })
            };

            let walker = {
                let (db, stop, writes, stable, what) = (db.clone(), stop.clone(), writes.clone(), stable.clone(), what.clone());
                tokio::spawn(async move {
                    let _guard = StopOnDrop(stop);
                    let mut walks = 0;
                    let mut passing_seen = 0;
                    // Until enough walks have run beside enough writes,
                    // however the two tasks are scheduled.
                    while walks < 15 || writes.load(Ordering::SeqCst) < 1500 {
                        assert!(!writer_gone.load(Ordering::SeqCst), "{}: the writer stopped early", what);
                        let count = [7, 1, 50, 3][walks % 4];
                        let mut cursor = "0".to_string();
                        let mut seen: Vec<String> = Vec::new();
                        loop {
                            let (next, page) = parts(&db.run(kind.scan("k", &cursor, Some(count))).await);
                            seen.extend(page.iter().step_by(kind.width()).cloned());
                            assert!(seen.len() <= 4 * (stable.len() + 40), "{}: the walk does not end", what);
                            if next == "0" {
                                break;
                            }
                            cursor = next;
                            tokio::task::yield_now().await;
                        }
                        assert!(seen.windows(2).all(|pair| pair[0] < pair[1]), "{}: not ascending, or an element twice", what);
                        let staying: Vec<&String> = seen.iter().filter(|member| member.len() == 5 && member.starts_with('s')).collect();
                        assert_eq!(staying.len(), stable.len(), "{}: walk {} returned {} of the staying elements", what, walks, staying.len());
                        assert!(staying.iter().zip(&stable).all(|(seen, stable)| *seen == stable), "{}", what);
                        passing_seen += seen.len() - staying.len();
                        walks += 1;
                    }
                    (walks, passing_seen)
                })
            };

            let (walks, passing_seen) = timeout(DEADLINE, walker).await.expect("the walks did not finish").expect("the walking task failed");
            timeout(DEADLINE, writer).await.expect("the writer did not stop").expect("the writing task failed");
            assert!(walks >= 15 && writes.load(Ordering::SeqCst) >= 1500, "{}", what);
            // The walks did run beside the writer: they saw some of what it
            // added.
            assert!(passing_seen > 0, "{}: no walk saw a passing element", what);
            if setup.format == 2 {
                db.check("k", true);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The cost of a call
// ---------------------------------------------------------------------------

/// A call on a per-element collection reads the records of its own
/// elements and no others. Every record outside one window is damaged
/// behind the engine's back (a value that is not text, a score that is not
/// one): the calls inside the window still answer, and any call that
/// reaches a damaged record reports it.
#[tokio::test]
async fn a_call_on_a_per_element_collection_reads_only_its_own_elements() {
    for kind in [Kind::Hash, Kind::Zset] {
        let mut db = Db::new(PER_ELEMENT);
        let all: Vec<String> = (0..1000).map(|n| format!("m{:04}", n)).collect();
        fill(&db, kind, "k", &all).await;
        let cid = db.cid("k");
        let window = 500..530;

        db.close();
        {
            let mut options = rocksdb::Options::default();
            options.create_if_missing(false);
            let raw = rocksdb::DB::open(&options, &db.path).unwrap();
            for (at, member) in all.iter().enumerate() {
                if !window.contains(&at) {
                    raw.put(keys::element_key(cid, keys::PART_MAIN, member.as_bytes()), [0xff, 0xfe]).unwrap();
                }
            }
        }
        db.reopen();

        // Inside the window: the cursor after m0499, thirty elements in
        // calls of ten. The last call ends exactly at the window's end; it
        // learns that something follows without reading what.
        let mut cursor = cursor_after(b"m0499");
        let mut seen = Vec::new();
        for _ in 0..3 {
            let (next, page) = parts(&db.run(kind.scan("k", &cursor, Some(10))).await);
            seen.extend(members_in(kind, &page));
            cursor = next;
        }
        assert_eq!(seen, all[window.clone()], "{}", kind.command());
        assert_eq!(cursor, cursor_after(b"m0529"));

        // Any call that has to return a damaged element fails, naming the key.
        for (start, count) in [("0".to_string(), 1), (cursor, 1), (cursor_after(b"m0499"), 31), (cursor_after(b"m0498"), 1)] {
            let reply = db.run(kind.scan("k", &start, Some(count))).await;
            assert!(
                matches!(&reply, Response::Error(message) if message.contains("Corrupt") && message.contains("\"k\"")),
                "{}: {:?}",
                kind.command(),
                reply
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Long members
// ---------------------------------------------------------------------------

/// A member longer than a cursor may name never ends a call: the call goes
/// on to the next member that is short enough. Every cursor a walk is given
/// is accepted back, and the walk is still complete.
#[tokio::test]
async fn a_call_never_ends_on_a_member_too_long_for_a_cursor() {
    let long = |prefix: &str, len: usize| format!("{}{}", prefix, "L".repeat(len - prefix.len()));
    let limit = MAX_CURSOR_MEMBER_BYTES;
    for setup in SETUPS {
        for kind in KINDS {
            let db = Db::new(setup);
            let what = format!("{}: {}", setup.name, kind.command());
            // In order: a, b (exactly the limit), c and d (too long), e,
            // f (too long), g, then three too long at the end.
            let all = vec![
                "a".to_string(), long("b", limit), long("c", limit + 1), long("d", 5000), "e".to_string(),
                long("f", limit + 1), "g".to_string(), long("x", 2000), long("y", 3000), long("z", limit + 1),
            ];
            fill(&db, kind, "k", &all).await;
            let expected = kind.expected(&all);

            for count in [1, 2, 3, 4, 10] {
                let (items, calls) = walk(&db, kind, "k", Some(count)).await;
                assert_eq!(items, expected, "{}, COUNT {}", what, count);
                let wanted: Vec<usize> = match count {
                    1 => vec![1, 1, 3, 2, 3],
                    2 => vec![2, 3, 2, 3],
                    3 => vec![5, 5],
                    4 => vec![5, 5],
                    _ => vec![10],
                };
                assert_eq!(calls, wanted, "{}, COUNT {}", what, count);
            }
            // A member of exactly the limit has the longest cursor there is.
            let (cursor, _) = parts(&db.run(kind.scan("k", &cursor_after(b"a"), Some(1))).await);
            assert_eq!(cursor, cursor_after(all[1].as_bytes()), "{}", what);
            assert!(cursor.len() <= MAX_CURSOR_DIGITS && cursor.len() > MAX_CURSOR_DIGITS - 3, "{} digits", cursor.len());
            // A cursor naming a longer member is not one any call gave out.
            let reply = db.run(kind.scan("k", &cursor_after(all[2].as_bytes()), Some(1))).await;
            assert_eq!(reply, error(INVALID_CURSOR), "{}", what);
        }
    }
}

// ---------------------------------------------------------------------------
// The wire, the embedded API
// ---------------------------------------------------------------------------

/// Send `request` and then a PING, and return everything up to the PING's
/// reply, which ends with `pong`.
async fn exchange(stream: &mut TcpStream, request: &[u8], ping: &[u8], pong: &[u8]) -> String {
    stream.write_all(request).await.unwrap();
    stream.write_all(ping).await.unwrap();
    let mut received = Vec::new();
    let mut buffer = [0u8; 4096];
    while !received.ends_with(pong) {
        let read = timeout(DEADLINE, stream.read(&mut buffer)).await.expect("no reply").unwrap();
        assert!(read > 0, "the server closed the connection after {:?}", String::from_utf8_lossy(&received));
        received.extend_from_slice(&buffer[..read]);
    }
    received.truncate(received.len() - pong.len());
    String::from_utf8(received).unwrap()
}

/// RESP: a two-element array of the cursor as a bulk string and an array of
/// bulk strings. Line protocol: the cursor on the first line, then one line
/// per item, or `(empty array)` when there is none.
#[tokio::test]
async fn the_reply_on_the_wire_in_both_protocols() {
    for format in [1, 2] {
        let dir = TempDir::new().unwrap();
        let options = StorageOptions { new_database_format: format, sync_mode: SyncMode::No, ..StorageOptions::default() };
        let storage = Arc::new(RocksDBStorage::with_options(dir.path().join("db"), &options).unwrap());
        let config = Config { server_port: 0, database_path: dir.path().join("db"), ..Config::default() };
        let bound = Server::new(config, storage).unwrap().bind().await.unwrap();
        let port = bound.local_addr().unwrap().port();
        let (shutdown, signal) = oneshot::channel::<()>();
        let server = tokio::spawn(bound.serve_with_shutdown(async move {
            let _ = signal.await;
        }));

        // RESP.
        let mut resp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let command = |args: &[&str]| {
            let mut bytes = format!("*{}\r\n", args.len());
            for arg in args {
                bytes.push_str(&format!("${}\r\n{}\r\n", arg.len(), arg));
            }
            bytes.into_bytes()
        };
        let ping = command(&["PING"]);
        let ask = |args: &[&str]| command(args);
        for (args, reply) in [
            (vec!["HSET", "h", "b", "2"], ":1\r\n"),
            (vec!["HSET", "h", "a", "1"], ":1\r\n"),
            (vec!["SADD", "s", "x", "y"], ":2\r\n"),
            (vec!["ZADD", "z", "1.5", "m"], ":1\r\n"),
            (vec!["HSCAN", "h", "0"], "*2\r\n$1\r\n0\r\n*4\r\n$1\r\na\r\n$1\r\n1\r\n$1\r\nb\r\n$1\r\n2\r\n"),
            (vec!["HSCAN", "h", "0", "COUNT", "1"], "*2\r\n$3\r\n353\r\n*2\r\n$1\r\na\r\n$1\r\n1\r\n"),
            (vec!["HSCAN", "h", "353", "COUNT", "1"], "*2\r\n$1\r\n0\r\n*2\r\n$1\r\nb\r\n$1\r\n2\r\n"),
            (vec!["SSCAN", "s", "0"], "*2\r\n$1\r\n0\r\n*2\r\n$1\r\nx\r\n$1\r\ny\r\n"),
            (vec!["ZSCAN", "z", "0"], "*2\r\n$1\r\n0\r\n*2\r\n$1\r\nm\r\n$3\r\n1.5\r\n"),
            (vec!["SSCAN", "nothing", "0"], "*2\r\n$1\r\n0\r\n*0\r\n"),
            (vec!["SSCAN", "h", "0"], "-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"),
            (vec!["SSCAN", "s", "x"], "-ERR Protocol error: Invalid cursor\r\n"),
            (vec!["SSCAN", "s", "0", "COUNT", "0"], "-ERR Protocol error: Invalid count\r\n"),
            (vec!["HSCAN", "h", "0", "MATCH", "a*"], "*2\r\n$1\r\n0\r\n*2\r\n$1\r\na\r\n$1\r\n1\r\n"),
            (vec!["HSCAN", "h", "0", "MATCH", "b", "COUNT", "1"], "*2\r\n$3\r\n353\r\n*0\r\n"),
            (vec!["SSCAN", "s", "0", "COUNT", "5", "MATCH", "[^x]"], "*2\r\n$1\r\n0\r\n*1\r\n$1\r\ny\r\n"),
            (
                vec!["HSCAN", "h", "0", "NOVALUES"],
                "-ERR Protocol error: HSCAN does not support the NOVALUES option; only MATCH and COUNT are supported\r\n",
            ),
        ] {
            assert_eq!(exchange(&mut resp, &ask(&args), &ping, b"+PONG\r\n").await, reply, "format {}: {:?}", format, args);
        }

        // The line protocol, on a connection of its own.
        let mut lines = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        for (line, reply) in [
            ("HSCAN h 0", "0\na\n1\nb\n2\n"),
            ("HSCAN h 0 COUNT 1", "353\na\n1\n"),
            ("SSCAN s 353", "0\nx\ny\n"),
            ("ZSCAN z 0", "0\nm\n1.5\n"),
            ("SSCAN nothing 0", "0\n(empty array)\n"),
            ("SSCAN s 377", "0\n(empty array)\n"),
            ("SSCAN h 0", "ERROR: WRONGTYPE Operation against a key holding the wrong kind of value\n"),
            ("SSCAN s x", "ERROR: Protocol error: Invalid cursor\n"),
            ("ZSCAN z 0 MATCH *", "0\nm\n1.5\n"),
            ("HSCAN h 0 MATCH b", "0\nb\n2\n"),
            ("HSCAN h 0 MATCH nothing*", "0\n(empty array)\n"),
            (
                "ZSCAN z 0 NOSCORES",
                "ERROR: Protocol error: ZSCAN does not support the NOSCORES option; only MATCH and COUNT are supported\n",
            ),
        ] {
            let request = format!("{}\n", line);
            assert_eq!(exchange(&mut lines, request.as_bytes(), b"PING\n", b"PONG\n").await, reply, "format {}: {:?}", format, line);
        }

        drop((resp, lines));
        shutdown.send(()).unwrap();
        timeout(DEADLINE, server).await.expect("the server did not stop").unwrap().unwrap();
    }
}

#[tokio::test]
async fn the_embedded_api_walks_collections() {
    for format in [1, 2] {
        let dir = TempDir::new().unwrap();
        let options = StorageOptions { new_database_format: format, sync_mode: SyncMode::No, ..StorageOptions::default() };
        let db = Database::open_with_options(dir.path().join("db"), &options).unwrap();
        for n in 0..300 {
            let name = format!("n{:03}", n);
            db.hset("h", &name, &format!("value {}", n)).await.unwrap();
            db.sadd("s", &[name.as_str()]).await.unwrap();
            db.zadd("z", n as f64 / 4.0, &name).await.unwrap();
        }

        let mut fields = Vec::new();
        let mut cursor = "0".to_string();
        loop {
            let (next, pairs) = db.hscan("h", &cursor, Some(64)).await.unwrap();
            fields.extend(pairs);
            if next == "0" {
                break;
            }
            cursor = next;
        }
        assert_eq!(fields.len(), 300);
        assert_eq!(fields[7], ("n007".to_string(), "value 7".to_string()));
        assert_eq!(fields.iter().cloned().collect::<HashMap<_, _>>(), db.hgetall("h").await.unwrap());

        let mut found = Vec::new();
        let mut cursor = "0".to_string();
        loop {
            let (next, members) = db.sscan("s", &cursor, None).await.unwrap();
            assert!(members.len() == 10);
            found.extend(members);
            if next == "0" {
                break;
            }
            cursor = next;
        }
        let mut whole = db.smembers("s").await.unwrap();
        whole.sort();
        assert_eq!(found, whole);

        let (next, scored) = db.zscan("z", "0", Some(3)).await.unwrap();
        assert_eq!(scored, vec![("n000".to_string(), 0.0), ("n001".to_string(), 0.25), ("n002".to_string(), 0.5)]);
        assert_eq!(next, cursor_after(b"n002"));
        let (next, scored) = db.zscan("z", &cursor_after(b"n298"), Some(3)).await.unwrap();
        assert_eq!((next.as_str(), scored), ("0", vec![("n299".to_string(), 74.75)]));

        assert_eq!(db.sscan("nothing", "0", None).await.unwrap(), ("0".to_string(), Vec::new()));
        // An error reply is an error, as for the other typed methods.
        assert!(db.sscan("h", "0", None).await.is_err());
        assert!(db.hscan("h", "not a cursor", None).await.is_err());
        assert!(db.zscan("z", "0", Some(0)).await.is_err());
    }
}

// ---------------------------------------------------------------------------
// Measurement
// ---------------------------------------------------------------------------

fn micros(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

/// A full walk with `COUNT 100` over 100,000 elements against one read of
/// everything, for each type and format. Run in a release build:
///
/// ```text
/// cargo test --offline --release --test scan_test a_full_walk_against_one_read -- --ignored --nocapture
/// ```
#[tokio::test]
#[ignore = "a measurement, not a test: run it by hand in a release build"]
async fn a_full_walk_against_one_read() {
    const SIZE: usize = 100_000;
    const COUNT: usize = 100;
    const ROUNDS: usize = 3;
    println!("| Type | Format | One read (ms) | Full walk, COUNT {} (ms) | Calls | Per call: median (us) | p99 (us) | max (us) | Walk / read |", COUNT);
    println!("|---|---|---|---|---|---|---|---|---|");
    for kind in KINDS {
        for setup in [FORMAT1, DEFAULT] {
            let db = Db::new(setup);
            let names: Vec<String> = (0..SIZE).map(|n| format!("member-{:08}", n)).collect();
            let value = match kind {
                Kind::Hash => DataType::Hash(names.iter().map(|name| (name.clone(), format!("value-{}", name))).collect::<HashMap<_, _>>()),
                Kind::Set => DataType::Set(names.iter().cloned().collect::<HashSet<_>>()),
                Kind::Zset => DataType::SortedSet(
                    names.iter().enumerate().map(|(n, name)| (name.clone(), ((n * 7919) % SIZE) as f64)).collect::<BTreeMap<_, _>>(),
                ),
            };
            db.storage().set("k", value).await.unwrap();
            db.storage().flush().await.unwrap();

            let mut reads = Vec::new();
            let mut walks = Vec::new();
            let mut per_call = Vec::new();
            for _ in 0..ROUNDS {
                let started = Instant::now();
                let whole = kind.read_whole_unsorted(&db, "k").await;
                reads.push(started.elapsed());
                assert_eq!(whole, SIZE * kind.width());

                let started = Instant::now();
                let mut cursor = "0".to_string();
                let mut elements = 0;
                loop {
                    let call = Instant::now();
                    let (next, page) = parts(&db.run(kind.scan("k", &cursor, Some(COUNT))).await);
                    per_call.push(call.elapsed());
                    elements += page.len() / kind.width();
                    if next == "0" {
                        break;
                    }
                    cursor = next;
                }
                walks.push(started.elapsed());
                assert_eq!(elements, SIZE);
            }
            reads.sort();
            walks.sort();
            per_call.sort();
            let (read, walked) = (reads[ROUNDS / 2], walks[ROUNDS / 2]);
            println!(
                "| {} | {} | {:.1} | {:.1} | {} | {:.1} | {:.1} | {:.1} | {:.1} |",
                kind.command(),
                setup.format,
                micros(read) / 1000.0,
                micros(walked) / 1000.0,
                per_call.len() / ROUNDS,
                micros(per_call[per_call.len() / 2]),
                micros(per_call[per_call.len() * 99 / 100]),
                micros(per_call[per_call.len() - 1]),
                walked.as_secs_f64() / read.as_secs_f64()
            );
        }
    }
}

impl Kind {
    /// The number of items one read of the whole collection returns.
    async fn read_whole_unsorted(self, db: &Db, key: &str) -> usize {
        let key = key.to_string();
        let reply = match self {
            Kind::Hash => db.run(Request::HGetAll { key }).await,
            Kind::Set => db.run(Request::SMembers { key }).await,
            Kind::Zset => db.run(Request::ZRange { key, start: 0, stop: -1, with_scores: true }).await,
        };
        match reply {
            Response::Array(items) => items.len(),
            other => panic!("{:?}", other),
        }
    }
}

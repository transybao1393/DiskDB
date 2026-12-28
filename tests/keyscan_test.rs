//! Key enumeration: `SCAN` and `KEYS` (`diskdb::keyscan`), on both storage
//! formats.
//!
//! What is here:
//!
//! - a full walk returns exactly the keys a model says it should, for
//!   every `COUNT`, with and without `MATCH` and `TYPE`, on keyspaces with
//!   every type, with collections stored per element, and with 100,000
//!   keys; `KEYS` returns the same;
//! - walks beside tasks that create, delete and expire keys and beside the
//!   sweeper: every key that stays is returned exactly once and nothing
//!   that never was a key is returned;
//! - the cursor table: unknown and forgotten cursors, a repeated call, the
//!   end of a walk, many walks at once, a restart;
//! - keys whose value has expired, swept or not;
//! - what goes over the wire on both servers in both protocols, the
//!   errors, `MULTI`, the settings and the command statistics;
//! - the real binary: a cursor does not outlive the process.
//!
//! Nothing here depends on how fast anything is.

mod common;

use common::wire::{self, bulk, bulks, Client, Value};
use diskdb::clock::ManualClock;
use diskdb::commands::{CommandExecutor, TransactionOutcome};
use diskdb::config::SyncMode;
use diskdb::glob;
use diskdb::keyscan::{self, KeyType, UNKNOWN_CURSOR};
use diskdb::protocol::{Request, Response};
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

const T0: u64 = 1_700_000_000_000;
const NOT_IN_A_TRANSACTION: &str = "ERR Command not allowed inside a transaction";
const EXECABORT: &str = "EXECABORT Transaction discarded because of previous errors.";

// ---------------------------------------------------------------------------
// Databases
// ---------------------------------------------------------------------------

/// A storage format and, for format 2, the number of entries from which a
/// collection is stored one record per entry.
#[derive(Clone, Copy, Debug)]
struct Setup {
    name: &'static str,
    format: u32,
    entries: usize,
}

const FORMAT1: Setup = Setup { name: "format 1", format: 1, entries: 128 };
/// Format 2 as shipped: inline up to 128 entries.
const DEFAULT: Setup = Setup { name: "format 2, default thresholds", format: 2, entries: 128 };
/// Format 2 with every collection stored per element.
const PER_ELEMENT: Setup = Setup { name: "format 2, per element", format: 2, entries: 0 };

const SETUPS: [Setup; 3] = [FORMAT1, DEFAULT, PER_ELEMENT];

struct Db {
    // Declared first so the database closes before its directory goes.
    open: Option<(Arc<RocksDBStorage>, Arc<CommandExecutor>)>,
    clock: Arc<ManualClock>,
    setup: Setup,
    path: PathBuf,
    _dir: TempDir,
}

impl Db {
    fn new(setup: Setup) -> Db {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let mut db = Db { open: None, clock: Arc::new(ManualClock::new(T0)), setup, path, _dir: dir };
        db.reopen();
        db
    }

    /// Close the database and open it again, as a restart of the server
    /// does: with a new executor.
    fn reopen(&mut self) {
        self.open = None;
        let options = StorageOptions {
            new_database_format: self.setup.format,
            inline_max_entries: self.setup.entries,
            block_cache_bytes: 8 * 1024 * 1024,
            background_threads: 2,
            sync_mode: SyncMode::No,
            ..StorageOptions::default()
        };
        let storage = Arc::new(RocksDBStorage::with_options(&self.path, &options).unwrap());
        let executor = Arc::new(CommandExecutor::with_clock(storage.clone(), self.clock.clone()));
        self.open = Some((storage, executor));
    }

    fn executor(&self) -> &Arc<CommandExecutor> {
        &self.open.as_ref().expect("the database is open").1
    }

    fn check_clean(&self) {
        let (storage, _) = self.open.as_ref().expect("the database is open");
        if let Some(report) = storage.check().unwrap() {
            assert!(report.is_clean(), "{:#?}", report.problems);
        }
    }

    /// Run a command given as its arguments. It must not answer with an
    /// error.
    async fn run(&self, args: &[&str]) -> Response {
        let reply = run(self.executor(), args).await;
        assert!(!matches!(reply, Response::Error(_)), "{}: {:?} replied {:?}", self.setup.name, args, reply);
        reply
    }
}

/// Run a command given as its arguments. An `Err`, of the parser or of the
/// executor, becomes the error reply a client would see.
async fn run(executor: &CommandExecutor, args: &[&str]) -> Response {
    match Request::from_args(args.iter().map(|arg| arg.to_string()).collect()) {
        Ok(request) => match executor.execute(request).await {
            Ok(reply) => reply,
            Err(e) => Response::Error(e.to_string()),
        },
        Err(e) => Response::Error(e.to_string()),
    }
}

fn error(message: &str) -> Response {
    Response::Error(message.to_string())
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

/// One call of `SCAN`: the reply's cursor and keys, or the error.
async fn scan_call(
    executor: &CommandExecutor,
    cursor: u64,
    pattern: Option<&str>,
    count: Option<usize>,
    key_type: Option<KeyType>,
) -> Result<(u64, Vec<String>), String> {
    let request = Request::Scan { cursor, pattern: pattern.map(str::to_string), count, key_type };
    match executor.execute(request).await {
        Ok(Response::Array(parts)) if parts.len() == 2 => match &parts[0] {
            Response::String(Some(next)) => {
                // What a client does with it: a 64-bit integer, signed or not.
                let number: u64 = next.parse().unwrap_or_else(|_| panic!("the cursor {:?} is not a number", next));
                assert!(i64::try_from(number).is_ok(), "the cursor {} does not fit a signed 64-bit integer", number);
                assert_eq!(&number.to_string(), next, "the cursor is not in its plain decimal form");
                Ok((number, strings_of(&parts[1])))
            }
            other => panic!("expected a cursor, got {:?}", other),
        },
        Ok(Response::Error(message)) => Err(message),
        Ok(other) => panic!("expected [cursor, [keys]], got {:?}", other),
        Err(e) => Err(e.to_string()),
    }
}

/// A complete walk from cursor 0: the keys in the order they came, and the
/// number of calls. Checks of every call: it returns at most `COUNT` keys,
/// in ascending order and after those of the call before, and its cursor
/// is a new one.
async fn walk(
    executor: &CommandExecutor,
    pattern: Option<&str>,
    count: Option<usize>,
    key_type: Option<KeyType>,
) -> Result<(Vec<String>, usize), String> {
    let most = count.unwrap_or(keyscan::DEFAULT_COUNT).min(keyscan::MAX_COUNT);
    let mut keys: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let (mut cursor, mut calls) = (0, 0);
    loop {
        let (next, page) = scan_call(executor, cursor, pattern, count, key_type).await?;
        calls += 1;
        assert!(page.len() <= most, "a call with COUNT {:?} returned {} keys", count, page.len());
        for key in &page {
            if let Some(last) = keys.last() {
                assert!(last.as_bytes() < key.as_bytes(), "{:?} came after {:?}", key, last);
            }
            keys.push(key.clone());
        }
        if next == 0 {
            return Ok((keys, calls));
        }
        assert!(seen.insert(next), "the cursor {} was issued twice in one walk", next);
        assert!(calls <= 10_000_000, "the walk does not end");
        cursor = next;
    }
}

// ---------------------------------------------------------------------------
// A keyspace with every type, and its model
// ---------------------------------------------------------------------------

/// What the database should hold: each key and the type of its value.
type Model = BTreeMap<String, KeyType>;

/// The keys of `model` a walk with these filters returns, in order.
fn expected(model: &Model, pattern: Option<&str>, key_type: Option<KeyType>) -> Vec<String> {
    model
        .iter()
        .filter(|(key, found)| {
            pattern.is_none_or(|pattern| glob::matches(pattern.as_bytes(), key.as_bytes()))
                && key_type.is_none_or(|asked| asked == **found)
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// Store a value of `key_type` with `size` elements (a string or a JSON
/// document has no elements) at `key`.
async fn store(db: &Db, model: &mut Model, key: &str, key_type: KeyType, size: usize) {
    // Elements named like keys: an element record that leaked into a walk
    // would look like one.
    let elements: Vec<String> = (0..size.max(1)).map(|index| format!("s:{:04}", index)).collect();
    for chunk in elements.chunks(100) {
        let mut args: Vec<&str> = Vec::new();
        match key_type {
            KeyType::String => args.extend(["SET", key, "value"]),
            KeyType::Json => args.extend(["JSON.SET", key, "$", "{\"a\":[1,2,3]}"]),
            KeyType::List => {
                args.extend(["RPUSH", key]);
                args.extend(chunk.iter().map(String::as_str));
            }
            KeyType::Set => {
                args.extend(["SADD", key]);
                args.extend(chunk.iter().map(String::as_str));
            }
            KeyType::Hash => {
                args.extend(["HSET", key]);
                for element in chunk {
                    args.extend([element.as_str(), "user:1"]);
                }
            }
            KeyType::ZSet => {
                args.extend(["ZADD", key]);
                for element in chunk {
                    args.extend(["1.5", element.as_str()]);
                }
            }
            KeyType::Stream => {
                for element in chunk {
                    db.run(&["XADD", key, "*", "user:1", element]).await;
                }
                continue;
            }
        }
        db.run(&args).await;
    }
    model.insert(key.to_string(), key_type);
}

/// About a thousand keys: every type, small and large values, and names
/// that sort before, around and after everything else.
async fn populate(db: &Db) -> Model {
    let mut model = Model::new();
    for index in 0..600 {
        store(db, &mut model, &format!("s:{:04}", index), KeyType::String, 0).await;
    }
    for (prefix, key_type) in [
        ("l", KeyType::List),
        ("set", KeyType::Set),
        ("h", KeyType::Hash),
        ("z", KeyType::ZSet),
        ("x", KeyType::Stream),
        ("j", KeyType::Json),
    ] {
        for index in 0..40 {
            store(db, &mut model, &format!("{}:{:04}", prefix, index), key_type, 3).await;
        }
        // Well past the inline thresholds of every setup.
        for index in 0..2 {
            store(db, &mut model, &format!("{}:large:{}", prefix, index), key_type, 300).await;
        }
    }
    for index in 0..50 {
        store(db, &mut model, &format!("user:{}", index), KeyType::String, 0).await;
    }
    let special = [
        "", " ", "a b", "é", "日本語", "\u{1}", "\u{1}x", "k\0nul", "user", "userx", "[x]", "a*b", "axb", "back\\slash",
        "\u{10FFFF}", "~", "line\r\nbreak", "S:0001",
    ];
    for (index, key) in special.iter().enumerate() {
        store(db, &mut model, key, KeyType::ALL[index % KeyType::ALL.len()], 5).await;
    }
    model
}

const PATTERNS: [&str; 22] = [
    "*", "user:*", "user:1*", "s:00*", "*:0001", "?:*", "[hz]:*", "[^s]*", "user", "user:7", "", "nothing*", "*é*",
    "a\\*b", "a?b", "\u{1}*", "\0*", "k\0*", "*large*", "s:0[0-2]?[^5]", "\\[x\\]", "*\\\\*",
];

// ---------------------------------------------------------------------------
// Full walks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_walk_returns_the_keys_that_match_each_once_whatever_the_count() {
    for setup in SETUPS {
        let db = Db::new(setup);
        let model = populate(&db).await;
        let executor = db.executor();
        assert_eq!(db.run(&["DBSIZE"]).await, Response::Integer(model.len() as i64), "{}", setup.name);

        for count in [None, Some(1), Some(2), Some(3), Some(7), Some(64), Some(999), Some(10_000), Some(5_000_000)] {
            let what = format!("{}, COUNT {:?}", setup.name, count);
            let (keys, calls) = walk(executor, None, count, None).await.unwrap();
            assert_eq!(keys, expected(&model, None, None), "{}", what);
            // Every call but the last looks at COUNT keys, and no empty
            // call follows the one that reaches the last key.
            let per_call = count.unwrap_or(10).min(10_000);
            assert_eq!(calls, model.len().div_ceil(per_call), "{}", what);
            for pattern in PATTERNS {
                let (keys, _) = walk(executor, Some(pattern), count, None).await.unwrap();
                assert_eq!(keys, expected(&model, Some(pattern), None), "{}, MATCH {:?}", what, pattern);
            }
            for key_type in KeyType::ALL {
                let (keys, _) = walk(executor, None, count, Some(key_type)).await.unwrap();
                assert_eq!(keys, expected(&model, None, Some(key_type)), "{}, TYPE {:?}", what, key_type);
                assert!(!keys.is_empty());
            }
        }
        // Both filters together.
        for count in [Some(5), Some(700)] {
            for pattern in PATTERNS {
                for key_type in KeyType::ALL {
                    let (keys, _) = walk(executor, Some(pattern), count, Some(key_type)).await.unwrap();
                    let what = format!("{}, COUNT {:?}, MATCH {:?}, TYPE {:?}", setup.name, count, pattern, key_type);
                    assert_eq!(keys, expected(&model, Some(pattern), Some(key_type)), "{}", what);
                }
            }
        }
        // `KEYS` is the walk in one reply.
        for pattern in PATTERNS {
            let reply = db.run(&["KEYS", pattern]).await;
            assert_eq!(strings_of(&reply), expected(&model, Some(pattern), None), "{}: KEYS {:?}", setup.name, pattern);
        }
        // What `TYPE` says of a key is the name `SCAN ... TYPE` takes.
        for (key, key_type) in &model {
            let reply = run(executor, &["TYPE", key]).await;
            assert_eq!(reply, Response::String(Some(key_type.name().to_string())), "{}: {:?}", setup.name, key);
        }
        // Every walk reached its end, so no cursor is left.
        assert_eq!(executor.scan_cursors().len(), 0, "{}", setup.name);
        db.check_clean();
    }
}

/// A pattern with a literal start is answered from the keys that start
/// with it: the number of calls of a walk is that of those keys.
#[tokio::test]
async fn a_literal_prefix_bounds_the_calls_of_a_walk() {
    for setup in SETUPS {
        let db = Db::new(setup);
        let model = populate(&db).await;
        let executor = db.executor();
        for (pattern, under_prefix) in [("user:*", 50usize), ("user:1*", 11), ("user:*9", 50), ("l:large:*", 2), ("zzz*", 0)] {
            for count in [1, 3, 10] {
                let (keys, calls) = walk(executor, Some(pattern), Some(count), None).await.unwrap();
                assert_eq!(keys, expected(&model, Some(pattern), None));
                assert_eq!(calls, usize::max(1, under_prefix.div_ceil(count)), "{}: {:?} COUNT {}", setup.name, pattern, count);
            }
        }
        // A pattern without a wildcard is one key and one call.
        for pattern in ["user:7", "nobody", "s:0300", ""] {
            let (keys, calls) = walk(executor, Some(pattern), Some(1), None).await.unwrap();
            assert_eq!((keys, calls), (expected(&model, Some(pattern), None), 1), "{}: {:?}", setup.name, pattern);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hundred_thousand_keys_and_large_collections() {
    for setup in [DEFAULT, FORMAT1] {
        let db = Db::new(setup);
        let executor = db.executor();
        let mut model = Model::new();
        // Format 1 rewrites a whole collection for every command that adds
        // to it: its collections are smaller here.
        let (collections, elements) = if setup.format == 2 { (8, 3_000) } else { (4, 400) };
        for (prefix, key_type) in
            [("big:list", KeyType::List), ("big:set", KeyType::Set), ("big:hash", KeyType::Hash), ("big:zset", KeyType::ZSet)]
        {
            for index in 0..collections {
                let owned = format!("{}:{}", prefix, index);
                let key = owned.as_str();
                for start in (0..elements).step_by(500) {
                    let names: Vec<String> = (start..start + 500).map(|element| format!("key:{:06}", element)).collect();
                    let mut args: Vec<&str> = Vec::new();
                    match key_type {
                        KeyType::List => args.extend(["RPUSH", key]),
                        KeyType::Set => args.extend(["SADD", key]),
                        KeyType::Hash => args.extend(["HSET", key]),
                        _ => args.extend(["ZADD", key]),
                    }
                    for name in &names {
                        match key_type {
                            KeyType::Hash => args.extend([name.as_str(), "v"]),
                            KeyType::ZSet => args.extend(["1", name.as_str()]),
                            _ => args.push(name.as_str()),
                        }
                    }
                    db.run(&args).await;
                }
                model.insert(owned, key_type);
            }
        }
        for start in (0..100_000).step_by(1_000) {
            let names: Vec<String> = (start..start + 1_000).map(|index| format!("key:{:06}", index)).collect();
            let mut args = vec!["MSET"];
            for name in &names {
                args.extend([name.as_str(), "v"]);
            }
            db.run(&args).await;
            model.extend(names.into_iter().map(|name| (name, KeyType::String)));
        }
        assert!(model.len() > 100_000);
        assert_eq!(db.run(&["DBSIZE"]).await, Response::Integer(model.len() as i64), "{}", setup.name);

        for count in [10, 1_000, 10_000] {
            let (keys, calls) = walk(executor, None, Some(count), None).await.unwrap();
            assert_eq!(keys.len(), model.len(), "{}, COUNT {}", setup.name, count);
            assert!(keys == expected(&model, None, None), "{}, COUNT {}: the walk differs from the model", setup.name, count);
            assert_eq!(calls, model.len().div_ceil(count), "{}, COUNT {}", setup.name, count);
        }
        for (pattern, key_type, count) in [
            (Some("key:0001*"), None, 10),
            (Some("key:0001*"), None, 1_000),
            (Some("*77"), None, 10_000),
            (Some("key:?9999?"), None, 5_000),
            (None, Some(KeyType::Set), 10_000),
            (None, Some(KeyType::ZSet), 777),
            (Some("big:*"), Some(KeyType::Hash), 3),
            (Some("*:1"), Some(KeyType::List), 10_000),
            (Some("nothing*"), None, 1),
            (Some("*nothing"), None, 10_000),
        ] {
            let (keys, calls) = walk(executor, pattern, Some(count), key_type).await.unwrap();
            let what = format!("{}: MATCH {:?} TYPE {:?} COUNT {}", setup.name, pattern, key_type, count);
            assert_eq!(keys, expected(&model, pattern, key_type), "{}", what);
            if pattern == Some("key:0001*") {
                // 100 keys have the prefix; the other 100,000 are not
                // looked at.
                assert_eq!(calls, 100usize.div_ceil(count), "{}", what);
            }
        }
        let reply = db.run(&["KEYS", "big:*"]).await;
        assert_eq!(strings_of(&reply), expected(&model, Some("big:*"), None), "{}", setup.name);
        assert_eq!(strings_of(&db.run(&["KEYS", "*"]).await).len(), model.len(), "{}", setup.name);

        // Eight walks at once, each with a cursor of its own.
        let model = Arc::new(model);
        let walks: Vec<_> = (0..8usize)
            .map(|index| {
                let (executor, model) = (executor.clone(), model.clone());
                tokio::spawn(async move {
                    let pattern = [None, Some("key:*"), Some("*5"), Some("big:*")][index % 4];
                    let (keys, _) = walk(&executor, pattern, Some(500 + index * 100), None).await.unwrap();
                    assert!(keys == expected(&model, pattern, None), "walk {} differs from the model", index);
                })
            })
            .collect();
        for walk in walks {
            walk.await.unwrap();
        }
        assert_eq!(executor.scan_cursors().len(), 0);
        assert_eq!(executor.scan_cursors().forgotten(), 0);
    }
}

// ---------------------------------------------------------------------------
// Walks beside writers
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Walks while other tasks create, replace, delete and expire keys between
/// and around the keys that stay, the clock moves, and the sweeper removes
/// what has expired.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn walks_beside_writers_and_the_sweeper_return_every_key_that_stays_exactly_once() {
    let db = Db::new(Setup { name: "format 2, small thresholds", format: 2, entries: 8 });
    let executor = db.executor().clone();
    let clock = db.clock.clone();

    // The keys that stay: never written again.
    let mut stable = Model::new();
    for index in 0..3_000 {
        let key = format!("stable:{:05}", index);
        let key_type = match index % 10 {
            0 => KeyType::Set,
            1 => KeyType::Hash,
            2 => KeyType::ZSet,
            3 => KeyType::List,
            _ => KeyType::String,
        };
        // 20 elements: stored per element with this setup.
        store(&db, &mut stable, &key, key_type, 20).await;
    }
    // Keys that had expired before any walk began, and that nothing has
    // removed yet.
    for index in 0..200 {
        db.run(&["SET", &format!("dead:{:03}", index), "v", "PX", "5"]).await;
        db.run(&["SADD", &format!("stable:{:05}dead", index * 10), "a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]).await;
        db.run(&["PEXPIRE", &format!("stable:{:05}dead", index * 10), "5"]).await;
    }
    clock.advance(10);
    let stable = Arc::new(stable);

    let stop = Arc::new(AtomicBool::new(false));
    let writes = Arc::new(AtomicU64::new(0));
    let mut background = Vec::new();
    for writer in 0..3u64 {
        let (executor, stop, writes) = (executor.clone(), stop.clone(), writes.clone());
        background.push(tokio::spawn(async move {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ (writer + 1));
            while !stop.load(Ordering::Relaxed) {
                // Keys of their own, and keys that sort directly after a
                // key that stays.
                let owned = match rng.below(3) {
                    0 => format!("vol:{}:{:03}", writer, rng.below(400)),
                    1 => format!("stable:{:05}v{}", rng.below(3_000), writer),
                    _ => format!("a-vol:{}:{:03}", writer, rng.below(400)),
                };
                let key = owned.as_str();
                let members: Vec<String> = (0..12).map(|index| format!("stable:{:05}", index)).collect();
                let mut args: Vec<&str> = Vec::new();
                match rng.below(8) {
                    0 | 1 => args.extend(["SET", key, "v"]),
                    2 => args.extend(["DEL", key]),
                    3 => {
                        args.extend(["DEL", key]);
                        run(&executor, &args).await;
                        args.clear();
                        args.extend(["SADD", key]);
                        args.extend(members.iter().map(String::as_str));
                    }
                    4 => {
                        args.extend(["DEL", key]);
                        run(&executor, &args).await;
                        args.clear();
                        args.extend(["RPUSH", key]);
                        args.extend(members.iter().map(String::as_str));
                    }
                    5 => args.extend(["SET", key, "v", "PX", "3"]),
                    6 => args.extend(["PEXPIRE", key, "2"]),
                    _ => args.extend(["DEL", key]),
                }
                run(&executor, &args).await;
                writes.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        }));
    }
    {
        // The clock, and the sweeper behind it.
        let (executor, stop, clock) = (executor.clone(), stop.clone(), clock.clone());
        background.push(tokio::spawn(async move {
            let mut removed = 0;
            while !stop.load(Ordering::Relaxed) {
                clock.advance(1);
                removed += executor.sweep_expired(300).await.unwrap().removed;
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert!(removed > 0, "the sweeper removed nothing");
        }));
    }

    let mut walkers = Vec::new();
    for walker in 0..6usize {
        let (executor, stable, writes) = (executor.clone(), stable.clone(), writes.clone());
        walkers.push(tokio::spawn(async move {
            let counts = [1, 5, 50, 1_000, 10_000, 17];
            let patterns = [None, Some("stable:*"), Some("*"), Some("vol:*"), Some("stable:01*"), Some("*:0000?")];
            for round in 0..6usize {
                let count = counts[(walker + round) % counts.len()];
                let pattern = patterns[(walker * 5 + round) % patterns.len()];
                let key_type = [None, None, Some(KeyType::Set), Some(KeyType::String)][(walker + round * 3) % 4];
                let before = writes.load(Ordering::Relaxed);
                let (keys, _) = walk(&executor, pattern, Some(count), key_type).await.unwrap();
                let what = format!("COUNT {} MATCH {:?} TYPE {:?}", count, pattern, key_type);
                // `walk` has checked that the keys ascend: none came twice.
                let returned: BTreeSet<&String> = keys.iter().collect();
                assert_eq!(returned.len(), keys.len(), "{}", what);
                for key in expected(&stable, pattern, key_type) {
                    assert!(returned.contains(&key), "{}: {:?} stayed and was not returned", what, key);
                }
                for key in &keys {
                    // Nothing but keys: of those that stay, or of the
                    // writers' kinds, and never one that had expired.
                    let known = stable.contains_key(key)
                        || key.starts_with("vol:")
                        || key.starts_with("a-vol:")
                        || (key.starts_with("stable:") && key.contains('v'));
                    assert!(known, "{}: {:?} is not a key anybody stored", what, key);
                    assert!(pattern.is_none_or(|pattern| glob::matches(pattern.as_bytes(), key.as_bytes())), "{}: {:?}", what, key);
                }
                // The walk really ran beside writes.
                if count == 1 {
                    assert!(writes.load(Ordering::Relaxed) > before, "{}: nothing was written during the walk", what);
                }
            }
        }));
    }
    for walker in walkers {
        walker.await.unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for task in background {
        task.await.unwrap();
    }
    assert_eq!(executor.scan_cursors().len(), 0);
    assert_eq!(executor.scan_cursors().forgotten(), 0);
    // Quiet again: a walk is the keys that stay and what the writers left,
    // and the database is whole.
    let (keys, _) = walk(&executor, Some("stable:?????"), Some(100), None).await.unwrap();
    assert_eq!(keys, expected(&stable, None, None));
    let reply = run(&executor, &["DBSIZE"]).await;
    let (all, _) = walk(&executor, None, Some(1_000), None).await.unwrap();
    assert_eq!(reply, Response::Integer(all.len() as i64));
    db.check_clean();
}

// ---------------------------------------------------------------------------
// Expired keys
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_key_whose_value_has_expired_is_never_returned() {
    for setup in [DEFAULT, PER_ELEMENT] {
        let db = Db::new(setup);
        let executor = db.executor();
        let mut model = Model::new();
        for index in 0..30 {
            store(&db, &mut model, &format!("stays:{:02}", index), KeyType::ALL[index % 7], 4).await;
        }
        let mut mortal = Model::new();
        for index in 0..30 {
            let key = format!("goes:{:02}", index);
            store(&db, &mut mortal, &key, KeyType::ALL[index % 7], 4).await;
            db.run(&["PEXPIRE", &key, &(100 + index).to_string()]).await;
        }
        store(&db, &mut mortal, "", KeyType::Set, 200).await;
        db.run(&["PEXPIRE", "", "100"]).await;
        let mut both = model.clone();
        both.extend(mortal.clone());

        // Not yet.
        db.clock.advance(99);
        assert_eq!(walk(executor, None, Some(7), None).await.unwrap().0, expected(&both, None, None));
        assert_eq!(strings_of(&db.run(&["KEYS", "goes:*"]).await).len(), 30);
        // One by one, at their millisecond.
        db.clock.advance(1);
        both.remove("");
        both.remove("goes:00");
        assert_eq!(walk(executor, None, Some(7), None).await.unwrap().0, expected(&both, None, None), "{}", setup.name);
        assert_eq!(strings_of(&db.run(&["KEYS", "*"]).await), expected(&both, None, None), "{}", setup.name);
        // All of them, with every filter, while the records are still
        // stored: nothing has swept.
        db.clock.advance(1_000);
        for count in [1, 4, 100] {
            for pattern in [None, Some("*"), Some("goes:*"), Some("goes:07"), Some("*:1?")] {
                for key_type in [None, Some(KeyType::Set), Some(KeyType::String), Some(KeyType::Stream)] {
                    let (keys, _) = walk(executor, pattern, Some(count), key_type).await.unwrap();
                    assert_eq!(keys, expected(&model, pattern, key_type), "{}: {:?} {:?}", setup.name, pattern, key_type);
                }
            }
        }
        assert_eq!(strings_of(&db.run(&["KEYS", "*"]).await), expected(&model, None, None));
        assert_eq!(strings_of(&db.run(&["KEYS", "goes:*"]).await), Vec::<String>::new());
        assert_eq!(db.run(&["DBSIZE"]).await, Response::Integer(model.len() as i64));
        // The same once the sweeper has been.
        let report = executor.sweep_expired(10_000).await.unwrap();
        assert_eq!(report.removed, 31, "{}", setup.name);
        assert_eq!(walk(executor, None, Some(4), None).await.unwrap().0, expected(&model, None, None));
        db.check_clean();
    }
}

// ---------------------------------------------------------------------------
// Cursors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cursors_are_remembered_until_the_walk_ends_or_the_table_is_full() {
    for setup in SETUPS {
        let mut db = Db::new(setup);
        let mut model = Model::new();
        for index in 0..40 {
            store(&db, &mut model, &format!("k{:02}", index), KeyType::String, 0).await;
        }
        let all = expected(&model, None, None);
        let executor = db.executor().clone();
        let table = executor.scan_cursors();
        let scan = |cursor: u64, count: usize| {
            let executor = executor.clone();
            async move { scan_call(&executor, cursor, None, Some(count), None).await }
        };

        // Not a number: refused by the parser, whatever the protocol.
        for cursor in ["abc", "-1", "+1", "1.5", "", "18446744073709551616", "0x10", "1 "] {
            assert_eq!(run(&executor, &["SCAN", cursor]).await, error("ERR invalid cursor"), "{:?}", cursor);
        }
        // A number nobody issued.
        for cursor in [1, 2, 12_345, u64::MAX, 1 << 62] {
            assert_eq!(scan(cursor, 10).await, Err(UNKNOWN_CURSOR.to_string()), "{}", cursor);
        }
        assert_eq!(table.len(), 0);

        // A walk holds its cursor and the one before; the end frees both.
        let (first, page) = scan(0, 10).await.unwrap();
        assert_eq!((page, table.len()), (all[..10].to_vec(), 1));
        let (second, page) = scan(first, 10).await.unwrap();
        assert_eq!((page, table.len()), (all[10..20].to_vec(), 2));
        // The same call again, as after a reply that was lost: the same
        // keys, and a cursor that continues at the same place.
        let (again, page) = scan(first, 10).await.unwrap();
        assert_eq!(page, all[10..20].to_vec());
        assert_ne!(again, second);
        assert_eq!(scan(again, 5).await.unwrap().1, all[20..25].to_vec());
        let (third, page) = scan(second, 10).await.unwrap();
        assert_eq!(page, all[20..30].to_vec());
        // `first` is no longer kept: the walk has moved two calls on.
        assert_eq!(scan(first, 10).await, Err(UNKNOWN_CURSOR.to_string()));
        let (end, page) = scan(third, 10).await.unwrap();
        assert_eq!((end, page), (0, all[30..].to_vec()));
        for cursor in [second, third] {
            assert_eq!(scan(cursor, 10).await, Err(UNKNOWN_CURSOR.to_string()), "{}: a finished walk's cursor", setup.name);
        }
        // An error leaves a cursor as it was.
        let (cursor, _) = scan(0, 30).await.unwrap();
        assert_eq!(run(&executor, &["SCAN", &cursor.to_string(), "COUNT", "0"]).await, error("ERR syntax error"));
        assert_eq!(scan(cursor, 30).await.unwrap(), (0, all[30..].to_vec()));

        // MATCH, TYPE and COUNT may change from call to call: the cursor
        // is a place among the keys and nothing else.
        let (cursor, page) = scan(0, 15).await.unwrap();
        assert_eq!(page.len(), 15);
        let (cursor, page) = scan_call(&executor, cursor, Some("*[05]"), Some(10), None).await.unwrap();
        assert_eq!(page, ["k15", "k20"]);
        let (cursor, page) = scan_call(&executor, cursor, None, Some(5), Some(KeyType::Hash)).await.unwrap();
        assert_eq!(page, Vec::<String>::new());
        assert_eq!(scan_call(&executor, cursor, Some("k3*"), Some(100), None).await.unwrap(), (0, all[30..].to_vec()));

        // A full table forgets the cursor that went unused longest.
        while table.len() > 0 {
            // (Left over from the repeated call above.)
            table.set_capacity(1);
            let (cursor, _) = scan(0, 39).await.unwrap();
            assert_eq!(scan(cursor, 39).await.unwrap().0, 0);
        }
        let forgotten = table.forgotten();
        table.set_capacity(3);
        let (a, _) = scan(0, 1).await.unwrap();
        let (b, _) = scan(0, 1).await.unwrap();
        let (c, _) = scan(0, 1).await.unwrap();
        assert_eq!((table.len(), table.forgotten()), (3, forgotten));
        // `a` is used: `b` is now the oldest, and goes for `d`.
        let (a2, page) = scan(a, 1).await.unwrap();
        assert_eq!(page, ["k01"]);
        assert_eq!((table.len(), table.forgotten()), (3, forgotten + 1));
        assert_eq!(scan(b, 1).await, Err(UNKNOWN_CURSOR.to_string()), "{}: a forgotten cursor", setup.name);
        // The walks that were not forgotten go on to their end.
        let mut keys = vec!["k00".to_string(), "k01".to_string()];
        let mut cursor = a2;
        while cursor != 0 {
            let (next, page) = scan(cursor, 4).await.unwrap();
            keys.extend(page);
            cursor = next;
        }
        assert_eq!(keys, all);
        assert_eq!(scan(c, 100).await.unwrap(), (0, all[1..].to_vec()));
        assert_eq!(table.len(), 0);

        // A restart: the cursor of the process before is unknown, with an
        // error that says so, and a walk from 0 works.
        table.set_capacity(100);
        let (cursor, _) = scan(0, 10).await.unwrap();
        drop(executor);
        db.reopen();
        let executor = db.executor();
        let refused = scan_call(executor, cursor, None, Some(10), None).await.unwrap_err();
        assert_eq!(refused, UNKNOWN_CURSOR);
        assert!(refused.contains("restart") && refused.contains("start again from cursor 0"), "{}", refused);
        assert_eq!(walk(executor, None, Some(10), None).await.unwrap().0, all, "{}", setup.name);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_walks_at_once_each_keep_their_place() {
    let db = Db::new(DEFAULT);
    let mut model = Model::new();
    for index in 0..500 {
        store(&db, &mut model, &format!("k{:03}", index), KeyType::String, 0).await;
    }
    let model = Arc::new(model);
    let executor = db.executor();

    // Room for all of them: every walk is right.
    let walks: Vec<_> = (0..64usize)
        .map(|index| {
            let (executor, model) = (executor.clone(), model.clone());
            tokio::spawn(async move {
                let pattern = [None, Some("k1*"), Some("*7"), Some("k[0-2]?[^3]")][index % 4];
                let (keys, _) = walk(&executor, pattern, Some(1 + index % 9), None).await.unwrap();
                assert_eq!(keys, expected(&model, pattern, None), "walk {}", index);
            })
        })
        .collect();
    for walk in walks {
        walk.await.unwrap();
    }
    assert_eq!((executor.scan_cursors().len(), executor.scan_cursors().forgotten()), (0, 0));

    // Room for two cursors and sixteen walks: a walk whose cursor was
    // forgotten is told so; a walk that is not told so is right.
    executor.scan_cursors().set_capacity(2);
    let walks: Vec<_> = (0..16usize)
        .map(|index| {
            let (executor, model) = (executor.clone(), model.clone());
            tokio::spawn(async move {
                let mut finished = 0;
                for _ in 0..20 {
                    match walk(&executor, None, Some(3 + index), None).await {
                        Ok((keys, _)) => {
                            assert_eq!(keys, expected(&model, None, None), "walk {}", index);
                            finished += 1;
                        }
                        Err(message) => assert_eq!(message, UNKNOWN_CURSOR),
                    }
                    tokio::task::yield_now().await;
                }
                finished
            })
        })
        .collect();
    let mut finished = 0;
    for walk in walks {
        finished += walk.await.unwrap();
    }
    assert!(executor.scan_cursors().forgotten() > 0);
    assert!(executor.scan_cursors().len() <= 2);
    println!("with room for 2 cursors, {} of 320 walks finished", finished);
    // Alone again, a walk finishes.
    assert_eq!(walk(executor, None, Some(3), None).await.unwrap().0, expected(&model, None, None));
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

#[test]
fn requests_parse_and_print() {
    for (line, shown) in [
        ("SCAN 0", "SCAN 0"),
        ("scan 00", "SCAN 0"),
        ("scan 17 match user:* count 100 type ZSET", "SCAN 17 MATCH user:* COUNT 100 TYPE zset"),
        ("SCAN 0 TYPE string COUNT 5", "SCAN 0 COUNT 5 TYPE string"),
        ("SCAN 0 COUNT 5 COUNT 7 MATCH a MATCH b", "SCAN 0 MATCH b COUNT 7"),
        ("SCAN 0 COUNT 99999999999", "SCAN 0 COUNT 99999999999"),
        ("SCAN 9223372036854775807 type rejson-rl", "SCAN 9223372036854775807 TYPE json"),
        ("keys *", "KEYS *"),
        ("KEYS user:[0-9]?\\*", "KEYS user:[0-9]?\\*"),
    ] {
        // `Request::parse` goes through the C parser when it is compiled
        // in, which has to hand these lines on.
        for request in [Request::parse(line).unwrap(), Request::parse_rust(line).unwrap()] {
            assert_eq!(request.to_string(), shown, "{:?}", line);
            assert_eq!(Request::parse(&request.to_string()).unwrap().to_string(), shown, "{:?}", line);
        }
    }
    for (line, message) in [
        ("SCAN", "ERR wrong number of arguments for 'scan' command"),
        ("SCAN x", "ERR invalid cursor"),
        ("SCAN -0", "ERR invalid cursor"),
        ("SCAN 0 COUNT", "ERR syntax error"),
        ("SCAN 0 MATCH", "ERR syntax error"),
        ("SCAN 0 TYPE", "ERR syntax error"),
        ("SCAN 0 COUNT 0", "ERR syntax error"),
        ("SCAN 0 COUNT -5", "ERR syntax error"),
        ("SCAN 0 COUNT ten", "ERR value is not an integer or out of range"),
        ("SCAN 0 COUNT 1.5", "ERR value is not an integer or out of range"),
        ("SCAN 0 NOVALUES", "ERR syntax error"),
        ("SCAN 0 5", "ERR syntax error"),
        ("SCAN 0 LIMIT 5", "ERR syntax error"),
        (
            "SCAN 0 TYPE sortedset",
            "ERR unknown type name 'sortedset': SCAN TYPE takes string, list, set, zset, hash, stream or json",
        ),
        ("KEYS", "ERR wrong number of arguments for 'keys' command"),
        ("KEYS a b", "ERR wrong number of arguments for 'keys' command"),
    ] {
        assert_eq!(Request::parse(line).unwrap_err().to_string(), message, "{:?}", line);
        assert_eq!(Request::parse_rust(line).unwrap_err().to_string(), message, "{:?}", line);
    }
    // Over RESP an argument is taken as it is: a pattern with spaces.
    let request =
        Request::from_resp_args(["scan", "0", "match", "a b*", "TYPE", "Hash"].map(|arg| arg.as_bytes().to_vec()).to_vec()).unwrap();
    assert!(
        matches!(&request, Request::Scan { cursor: 0, pattern: Some(pattern), count: None, key_type: Some(KeyType::Hash) } if pattern == "a b*"),
        "{:?}",
        request
    );
}

/// A transaction run by an embedded caller answers each of the two with
/// the error a connection gets when it queues them.
#[tokio::test]
async fn a_transaction_does_not_run_them() {
    let db = Db::new(DEFAULT);
    let executor = db.executor();
    db.run(&["SET", "a", "1"]).await;
    let requests = vec![
        Request::Scan { cursor: 0, pattern: None, count: None, key_type: None },
        Request::Keys { pattern: "*".to_string() },
        Request::Set { key: "b".to_string(), value: "2".to_string() },
        Request::DbSize,
    ];
    let outcome = executor.transaction(requests, None).await.unwrap();
    assert_eq!(
        outcome,
        TransactionOutcome::Executed(vec![
            error(NOT_IN_A_TRANSACTION),
            error(NOT_IN_A_TRANSACTION),
            Response::Ok,
            Response::Integer(2)
        ])
    );
    assert_eq!(strings_of(&db.run(&["KEYS", "*"]).await), ["a", "b"]);
    assert_eq!(executor.scan_cursors().len(), 0);
}

// ---------------------------------------------------------------------------
// Over the wire
// ---------------------------------------------------------------------------

fn err(message: &str) -> Value {
    Value::Error(message.to_string())
}

/// The cursor and the keys of a `SCAN` reply.
fn scan_reply(reply: &Value) -> (String, Vec<String>) {
    match reply.items() {
        [cursor, keys] => (cursor.text(), keys.items().iter().map(Value::text).collect()),
        other => panic!("expected [cursor, [keys]], got {:?}", other),
    }
}

async fn info_field(client: &mut Client, section: &str, field: &str) -> Option<String> {
    let text = client.call(&["INFO", section]).await.text();
    text.lines().find_map(|line| line.strip_prefix(&format!("{}:", field)).map(str::to_string))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_replies_on_the_wire_in_both_protocols() {
    for (kind, format) in wire::kinds_and_formats() {
        let what = format!("{:?}, format {}", kind, format);
        let server = wire::start(kind, format).await;
        let mut c = server.connect().await;

        // An empty database: the walk ends at once.
        assert_eq!(c.wire(&wire::resp(&["SCAN", "0"]), "*2\r\n$1\r\n0\r\n*0\r\n").await, "*2\r\n$1\r\n0\r\n*0\r\n", "{}", what);
        assert_eq!(c.wire(&wire::resp(&["KEYS", "*"]), "*0\r\n").await, "*0\r\n", "{}", what);

        for args in [
            vec!["SET", "b", "v"],
            vec!["SET", "a", "v"],
            vec!["RPUSH", "list", "1", "2"],
            vec!["SADD", "set", "1", "2"],
            vec!["HSET", "hash", "f", "v"],
            vec!["ZADD", "zset", "1", "m"],
            vec!["XADD", "stream", "1-1", "f", "v"],
            vec!["JSON.SET", "json", "$", "{\"a\":1}"],
            vec!["SET", "a key", "v"],
        ] {
            assert!(!matches!(c.call(&args).await, Value::Error(_)), "{}: {:?}", what, args);
        }
        let all = ["a", "a key", "b", "hash", "json", "list", "set", "stream", "zset"];

        // The cursor is a bulk string, the keys an array of bulk strings.
        let expected = "*2\r\n$1\r\n0\r\n*9\r\n$1\r\na\r\n$5\r\na key\r\n$1\r\nb\r\n$4\r\nhash\r\n$4\r\njson\r\n$4\r\nlist\r\n$3\r\nset\r\n$6\r\nstream\r\n$4\r\nzset\r\n";
        assert_eq!(c.wire(&wire::resp(&["SCAN", "0"]), expected).await, expected, "{}", what);
        assert_eq!(c.call(&["KEYS", "*"]).await, bulks(&all), "{}", what);
        assert_eq!(c.call(&["KEYS", "a*"]).await, bulks(&["a", "a key"]), "{}", what);
        assert_eq!(c.call(&["KEYS", "a ?ey"]).await, bulks(&["a key"]), "{}", what);
        assert_eq!(c.call(&["KEYS", "nothing"]).await, bulks(&[]), "{}", what);
        assert_eq!(c.call(&["SCAN", "0", "MATCH", "s*", "COUNT", "100"]).await, Value::Array(vec![bulk("0"), bulks(&["set", "stream"])]));
        // Every type by the name `TYPE` gives it.
        for key in ["a", "hash", "json", "list", "set", "stream", "zset"] {
            let name = c.call(&["TYPE", key]).await.text();
            let (cursor, keys) = scan_reply(&c.call(&["SCAN", "0", "TYPE", &name]).await);
            let expected: Vec<&str> = if name == "string" { vec!["a", "a key", "b"] } else { vec![key] };
            assert_eq!((cursor.as_str(), keys), ("0", expected.iter().map(|key| key.to_string()).collect()), "{}: {}", what, name);
        }
        assert_eq!(scan_reply(&c.call(&["SCAN", "0", "TYPE", "STRING", "MATCH", "?"]).await).1, ["a", "b"], "{}", what);

        // A walk in steps, as `redis-cli --scan` makes it; a COUNT above
        // the most one call looks at is taken, not refused.
        let (mut cursor, mut keys, mut calls) = ("0".to_string(), Vec::new(), 0);
        loop {
            let (next, page) = scan_reply(&c.call(&["SCAN", &cursor, "COUNT", "2"]).await);
            assert!(page.len() <= 2);
            keys.extend(page);
            calls += 1;
            if next == "0" {
                break;
            }
            assert!(next.parse::<i64>().is_ok_and(|number| number > 0), "{}: cursor {:?}", what, next);
            cursor = next;
        }
        assert_eq!((keys, calls), (all.map(String::from).to_vec(), 5), "{}", what);
        assert_eq!(scan_reply(&c.call(&["SCAN", "0", "COUNT", "1000000000"]).await), ("0".to_string(), all.map(String::from).to_vec()));

        // Errors.
        for (args, message) in [
            (vec!["SCAN"], "ERR wrong number of arguments for 'scan' command"),
            (vec!["SCAN", "x"], "ERR invalid cursor"),
            (vec!["SCAN", "-1"], "ERR invalid cursor"),
            (vec!["SCAN", "12345"], UNKNOWN_CURSOR),
            (vec!["SCAN", "0", "COUNT", "0"], "ERR syntax error"),
            (vec!["SCAN", "0", "COUNT", "x"], "ERR value is not an integer or out of range"),
            (vec!["SCAN", "0", "MATCH"], "ERR syntax error"),
            (vec!["SCAN", "0", "NOVALUES"], "ERR syntax error"),
            (
                vec!["SCAN", "0", "TYPE", "nosuch"],
                "ERR unknown type name 'nosuch': SCAN TYPE takes string, list, set, zset, hash, stream or json",
            ),
            (vec!["KEYS"], "ERR wrong number of arguments for 'keys' command"),
            (vec!["KEYS", "a", "b"], "ERR wrong number of arguments for 'keys' command"),
        ] {
            assert_eq!(c.call(&args).await, err(message), "{}: {:?}", what, args);
        }

        // The line protocol, on a connection of its own: the cursor, then
        // a key to a line.
        let mut lines = server.connect_silently().await;
        assert_eq!(lines.lines("SCAN 0 MATCH [ab]", 3).await, ["0", "a", "b"], "{}", what);
        assert_eq!(lines.lines("SCAN 0 TYPE zset COUNT 50", 2).await, ["0", "zset"], "{}", what);
        assert_eq!(lines.lines("SCAN 0 MATCH nothing*", 2).await, ["0", "(empty array)"], "{}", what);
        assert_eq!(lines.lines("KEYS s*", 2).await, ["set", "stream"], "{}", what);
        assert_eq!(lines.line("KEYS nothing*").await, "(empty array)", "{}", what);
        let page = lines.lines("SCAN 0 COUNT 3", 4).await;
        assert_eq!(page[1..], ["a", "a key", "b"], "{}", what);
        assert_eq!(lines.lines(&format!("SCAN {} COUNT 100", page[0]), 7).await, ["0", "hash", "json", "list", "set", "stream", "zset"]);
        assert_eq!(lines.line("SCAN x").await, "ERROR: ERR invalid cursor", "{}", what);
        assert_eq!(lines.line("SCAN 0 COUNT 0").await, "ERROR: ERR syntax error", "{}", what);
        assert_eq!(lines.line("SCAN 77").await, format!("ERROR: {}", UNKNOWN_CURSOR), "{}", what);
        assert_eq!(lines.line("KEYS").await, "ERROR: ERR wrong number of arguments for 'keys' command", "{}", what);

        // The commands are counted under their own names.
        for name in ["scan", "keys"] {
            let stat = info_field(&mut c, "commandstats", &format!("cmdstat_{}", name)).await;
            assert!(stat.as_deref().is_some_and(|stat| stat.starts_with("calls=") && !stat.starts_with("calls=0,")), "{}: {:?}", what, stat);
        }

        // Between MULTI and EXEC both are refused when they are queued,
        // and the transaction is then discarded.
        if format == 2 {
            for args in [vec!["SCAN", "0"], vec!["KEYS", "*"], vec!["SCAN", "0", "MATCH", "a*", "COUNT", "5"]] {
                assert_eq!(c.call(&["MULTI"]).await, wire::ok(), "{}", what);
                assert_eq!(c.call(&["SET", "in", "tx"]).await, Value::Simple("QUEUED".to_string()));
                assert_eq!(c.call(&args).await, err(NOT_IN_A_TRANSACTION), "{}: {:?}", what, args);
                assert_eq!(c.call(&["EXEC"]).await, err(EXECABORT), "{}", what);
            }
            assert_eq!(c.call(&["EXISTS", "in"]).await, Value::Int(0), "{}", what);
            // HSCAN, a read of one key, runs in a transaction, MATCH too.
            assert_eq!(c.call(&["MULTI"]).await, wire::ok());
            assert_eq!(c.call(&["HSET", "hash", "g", "w"]).await, Value::Simple("QUEUED".to_string()));
            assert_eq!(c.call(&["HSCAN", "hash", "0", "MATCH", "g*"]).await, Value::Simple("QUEUED".to_string()));
            assert_eq!(
                c.call(&["EXEC"]).await,
                Value::Array(vec![Value::Int(1), Value::Array(vec![bulk("0"), bulks(&["g", "w"])])]),
                "{}",
                what
            );
        }
        drop((c, lines));
        server.shut_down().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_settings_bound_the_cursors_and_the_reply_of_keys() {
    for (kind, format) in wire::kinds_and_formats() {
        let what = format!("{:?}, format {}", kind, format);
        let server = wire::start_with(kind, format, None, |config| {
            config.scan_cursors = 2;
            config.keys_limit = 5;
        })
        .await;
        let mut c = server.connect().await;
        assert_eq!((server.executor.scan_cursors().capacity(), server.executor.keys_limit()), (2, 5), "{}", what);
        for index in 0..5 {
            assert_eq!(c.call(&["SET", &format!("k{}", index), "v"]).await, wire::ok());
        }
        assert_eq!(c.call(&["SET", "other", "v"]).await, wire::ok());

        // Five keys are returned; six are not, and the error says what to
        // do instead.
        assert_eq!(c.call(&["KEYS", "k*"]).await, bulks(&["k0", "k1", "k2", "k3", "k4"]), "{}", what);
        let refused = c.call(&["KEYS", "*"]).await;
        assert!(
            refused.error().starts_with("ERR KEYS would return more than 5 keys (DISKDB_KEYS_LIMIT)") && refused.error().contains("SCAN"),
            "{}: {:?}",
            what,
            refused
        );
        assert_eq!(c.call(&["DEL", "other"]).await, Value::Int(1));
        assert_eq!(c.call(&["KEYS", "*"]).await.items().len(), 5, "{}", what);

        // Three walks, and room for two cursors.
        let (first, _) = scan_reply(&c.call(&["SCAN", "0", "COUNT", "1"]).await);
        let (second, _) = scan_reply(&c.call(&["SCAN", "0", "COUNT", "1"]).await);
        let (third, _) = scan_reply(&c.call(&["SCAN", "0", "COUNT", "1"]).await);
        assert_eq!(c.call(&["SCAN", &first]).await, err(UNKNOWN_CURSOR), "{}", what);
        for cursor in [second, third] {
            assert_eq!(scan_reply(&c.call(&["SCAN", &cursor]).await), ("0".to_string(), ["k1", "k2", "k3", "k4"].map(String::from).to_vec()));
        }
        drop(c);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// The binary
// ---------------------------------------------------------------------------

/// A `diskdb` server process, killed when dropped.
struct Process {
    child: Child,
    addr: SocketAddr,
}

impl Process {
    fn start(path: &Path, settings: &[(&str, &str)]) -> Process {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("DISKDB_") {
                command.env_remove(name);
            }
        }
        command
            .env("DISKDB_PATH", path)
            .env("DISKDB_PORT", "0")
            .env("DISKDB_BIND", "127.0.0.1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (name, value) in settings {
            command.env(name, value);
        }
        let mut process = Process { child: command.spawn().unwrap(), addr: "127.0.0.1:0".parse().unwrap() };
        let port = common::wait_for_tcp_port(&mut process.child, wire::DEADLINE);
        process.addr = SocketAddr::from(([127, 0, 0, 1], port));
        process
    }

    async fn connect(&self) -> Client {
        let mut client = Client::connect(self.addr).await;
        assert_eq!(client.call(&["PING"]).await, Value::Simple("PONG".to_string()));
        client
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_does_not_outlive_the_process_that_issued_it() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let server = Process::start(&path, &[("DISKDB_SCAN_CURSORS", "50"), ("DISKDB_KEYS_LIMIT", "30")]);
    let mut c = server.connect().await;
    let mut args = vec!["MSET".to_string()];
    for index in 0..30 {
        args.extend([format!("k{:02}", index), "v".to_string()]);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    assert_eq!(c.call(&args).await, wire::ok());
    assert_eq!(c.call(&["KEYS", "*"]).await.items().len(), 30);
    let (cursor, page) = scan_reply(&c.call(&["SCAN", "0", "COUNT", "10"]).await);
    assert_eq!(page.len(), 10);
    let (next, page) = scan_reply(&c.call(&["SCAN", &cursor, "COUNT", "10"]).await);
    assert_eq!(page[0], "k10");
    drop(c);
    drop(server);

    // The same database under a new process: neither cursor is known, and
    // the walk starts again from 0.
    let server = Process::start(&path, &[("DISKDB_KEYS_LIMIT", "29")]);
    let mut c = server.connect().await;
    for stale in [&cursor, &next] {
        assert_eq!(c.call(&["SCAN", stale, "COUNT", "10"]).await, err(UNKNOWN_CURSOR));
    }
    let (mut cursor, mut keys) = ("0".to_string(), Vec::new());
    loop {
        let (next, page) = scan_reply(&c.call(&["SCAN", &cursor, "COUNT", "7"]).await);
        keys.extend(page);
        if next == "0" {
            break;
        }
        cursor = next;
    }
    assert_eq!(keys, (0..30).map(|index| format!("k{:02}", index)).collect::<Vec<_>>());
    // The limit of this process is one key short.
    assert!(c.call(&["KEYS", "*"]).await.error().contains("more than 29 keys"));
}

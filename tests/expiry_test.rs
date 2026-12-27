//! Key expiry on a format-2 database, with a clock the test moves.
//!
//! - every command and option of expiry, its replies and its errors;
//! - what the other commands do with a key that has an expiry time, and
//!   with one whose time has passed and whose record is still there;
//! - the sweeper: what it removes, how it walks, when the clock guard
//!   refuses, and that it stops;
//! - the storage format marker;
//! - a model: the same seeded stream of commands is run on the database and
//!   on a small in-memory model of Redis's rules, and every reply must be
//!   the same ([`the_database_matches_a_model_of_expiry`]).
//!
//! Nothing here waits for time to pass, except the test of the background
//! task, which polls with a long deadline.

use diskdb::clock::{Clock, ManualClock};
use diskdb::commands::{CommandExecutor, SweepReport};
use diskdb::protocol::{parse_integer, Request, Response};
use diskdb::storage::format::{FormatMarker, FORMAT_MARKER_KEY};
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::v2::check::CheckReport;
use diskdb::storage::Storage;
use diskdb::sweeper::{SweepLoop, SweepTurn, Sweeper, SweeperSettings};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// The time the clock shows when a test begins.
const T0: u64 = 1_700_000_000_000;
const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";
const NOT_AN_INTEGER: &str = "ERR value is not an integer or out of range";
const SYNTAX: &str = "ERR syntax error";
/// Upper bound for what should happen promptly; only reached when
/// something is broken.
const DEADLINE: Duration = Duration::from_secs(60);

/// A database with a clock of its own.
struct Db {
    dir: Arc<TempDir>,
    options: StorageOptions,
    clock: Arc<ManualClock>,
    storage: Arc<RocksDBStorage>,
    executor: Arc<CommandExecutor>,
}

impl Db {
    /// A new format-2 database with the default settings.
    fn new() -> Db {
        Db::with(StorageOptions::default())
    }

    /// A new format-2 database in which a collection of more than four
    /// entries is stored per element.
    fn small() -> Db {
        Db::with(StorageOptions { inline_max_entries: 4, inline_max_bytes: 96, ..StorageOptions::default() })
    }

    fn with(options: StorageOptions) -> Db {
        Db::open(Arc::new(TempDir::new().unwrap()), options, Arc::new(ManualClock::new(T0)))
    }

    fn open(dir: Arc<TempDir>, options: StorageOptions, clock: Arc<ManualClock>) -> Db {
        let storage = Arc::new(RocksDBStorage::with_options(dir.path().join("db"), &options).unwrap());
        let executor = Arc::new(CommandExecutor::with_clock(storage.clone(), clock.clone()));
        Db { dir, options, clock, storage, executor }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("db")
    }

    /// Close the database and open it again, with the same clock.
    fn reopen(self) -> Db {
        let Db { dir, options, clock, storage, executor } = self;
        drop(executor);
        drop(storage);
        Db::open(dir, options, clock)
    }

    /// Close the database and return its directory.
    fn close(self) -> Arc<TempDir> {
        self.dir.clone()
    }

    /// Run a command given as a RESP client would send it. An error of any
    /// kind is an error reply with its text.
    async fn run<S: AsRef<str>>(&self, args: &[S]) -> Response {
        let args: Vec<Vec<u8>> = args.iter().map(|arg| arg.as_ref().as_bytes().to_vec()).collect();
        let request = match Request::from_resp_args(args) {
            Ok(request) => request,
            Err(error) => return Response::Error(error.to_string()),
        };
        match self.executor.execute(request).await {
            Ok(reply) => reply,
            Err(error) => Response::Error(error.to_string()),
        }
    }

    async fn int(&self, args: &[&str]) -> i64 {
        match self.run(args).await {
            Response::Integer(value) => value,
            other => panic!("{:?}: expected an integer, got {:?}", args, other),
        }
    }

    async fn error(&self, args: &[&str]) -> String {
        match self.run(args).await {
            Response::Error(message) => message,
            other => panic!("{:?}: expected an error, got {:?}", args, other),
        }
    }

    async fn ok(&self, args: &[&str]) {
        assert_eq!(self.run(args).await, Response::Ok, "{:?}", args);
    }

    /// `GET`: the value, or `None`.
    async fn get(&self, key: &str) -> Option<String> {
        match self.run(&["GET", key]).await {
            Response::String(value) => value,
            Response::Null => None,
            other => panic!("GET {}: {:?}", key, other),
        }
    }

    async fn pttl(&self, key: &str) -> i64 {
        self.int(&["PTTL", key]).await
    }

    /// The expiry time of `key` in milliseconds since 1970, -1 or -2.
    async fn expires_at(&self, key: &str) -> i64 {
        self.int(&["PEXPIRETIME", key]).await
    }

    fn advance(&self, ms: u64) {
        self.clock.advance(ms);
    }

    /// The consistency checker finds nothing wrong.
    fn check(&self, context: &str) -> CheckReport {
        let report = self.storage.check().unwrap().expect("a format-2 database has a checker");
        assert!(report.problems.is_empty(), "{}: {:?}", context, report.problems);
        report
    }

    /// Sweep until the walk has reached the last key once, `budget` keys at
    /// a time, and return what all the sweeps did together.
    async fn sweep_all(&self, budget: usize) -> SweepReport {
        let mut total = SweepReport::default();
        for _ in 0..1_000_000 {
            let report = self.executor.sweep_expired(budget).await.unwrap();
            total.scanned += report.scanned;
            total.removed += report.removed;
            total.failed += report.failed;
            if report.finished_pass || report.idle {
                total.finished_pass = report.finished_pass;
                total.idle = report.idle;
                return total;
            }
        }
        panic!("the walk never reached the last key");
    }

    /// A collection of `count` elements of the type `kind` at `key`.
    async fn fill(&self, kind: &str, key: &str, count: usize) {
        let items: Vec<String> = (0..count).map(|i| format!("e{:04}", i)).collect();
        let mut args: Vec<String>;
        match kind {
            "string" => args = vec!["SET".into(), key.into(), "v".repeat(count.max(1))],
            "json" => args = vec!["JSON.SET".into(), key.into(), "$".into(), format!("{{\"n\":{}}}", count)],
            "list" => {
                args = vec!["RPUSH".into(), key.into()];
                args.extend(items);
            }
            "set" => {
                args = vec!["SADD".into(), key.into()];
                args.extend(items);
            }
            "hash" => {
                args = vec!["HSET".into(), key.into()];
                args.extend(items.into_iter().flat_map(|item| [item.clone(), format!("v-{}", item)]));
            }
            "zset" => {
                args = vec!["ZADD".into(), key.into()];
                args.extend(items.into_iter().enumerate().flat_map(|(i, item)| [i.to_string(), item]));
            }
            "stream" => {
                for i in 0..count.max(1) {
                    let id = format!("{}-0", i + 1);
                    assert!(matches!(self.run(&["XADD", key, &id, "f", "v"]).await, Response::String(Some(_))));
                }
                return;
            }
            other => panic!("no such type: {}", other),
        }
        let reply = self.run(&args).await;
        assert!(!matches!(reply, Response::Error(_)), "{} {}: {:?}", kind, key, reply);
    }
}

const TYPES: [&str; 7] = ["string", "list", "set", "hash", "zset", "json", "stream"];
/// The types that have a per-element encoding.
const COLLECTIONS: [&str; 5] = ["list", "set", "hash", "zset", "stream"];

fn bulk(text: &str) -> Response {
    Response::String(Some(text.to_string()))
}

/// The marker stored in the database at `path`, which must be closed.
fn stored_marker(path: &Path) -> FormatMarker {
    let raw = rocksdb::DB::open_for_read_only(&rocksdb::Options::default(), path, false).unwrap();
    FormatMarker::decode(&raw.get(FORMAT_MARKER_KEY).unwrap().expect("the database has no marker")).unwrap()
}

fn marker(format_version: u32, min_reader_version: u32) -> FormatMarker {
    FormatMarker { format_version, min_reader_version }
}

// ---------------------------------------------------------------------------
// EXPIRE, PEXPIRE, EXPIREAT, PEXPIREAT, TTL, PTTL, EXPIRETIME, PEXPIRETIME
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_key_expires_when_its_time_is_reached_and_not_a_millisecond_before() {
    let db = Db::new();
    db.ok(&["SET", "k", "v"]).await;
    for command in ["TTL", "PTTL", "EXPIRETIME", "PEXPIRETIME"] {
        assert_eq!(db.int(&[command, "k"]).await, -1, "{}: a key without an expiry time", command);
        assert_eq!(db.int(&[command, "missing"]).await, -2, "{}: no key", command);
    }

    assert_eq!(db.int(&["EXPIRE", "k", "100"]).await, 1);
    assert_eq!(db.int(&["TTL", "k"]).await, 100);
    assert_eq!(db.int(&["PTTL", "k"]).await, 100_000);
    assert_eq!(db.int(&["PEXPIRETIME", "k"]).await, (T0 + 100_000) as i64);
    assert_eq!(db.int(&["EXPIRETIME", "k"]).await, ((T0 + 100_000) / 1000) as i64);

    // TTL rounds to the nearest second, as Redis does.
    db.advance(499);
    assert_eq!(db.int(&["TTL", "k"]).await, 100);
    db.advance(2);
    assert_eq!(db.int(&["PTTL", "k"]).await, 99_499);
    assert_eq!(db.int(&["TTL", "k"]).await, 99);

    // One millisecond before the time: all there.
    db.advance(99_498);
    assert_eq!(db.int(&["PTTL", "k"]).await, 1);
    assert_eq!(db.int(&["TTL", "k"]).await, 0);
    assert_eq!(db.get("k").await.as_deref(), Some("v"));
    assert_eq!(db.int(&["EXISTS", "k"]).await, 1);
    assert_eq!(db.int(&["DBSIZE"]).await, 1);

    // At the time: gone for every command, though nothing has removed it.
    db.advance(1);
    assert_eq!(db.clock.now_ms(), T0 + 100_000);
    assert_eq!(db.get("k").await, None);
    assert_eq!(db.int(&["EXISTS", "k"]).await, 0);
    assert_eq!(db.run(&["TYPE", "k"]).await, bulk("none"));
    assert_eq!(db.int(&["DBSIZE"]).await, 0);
    for command in ["TTL", "PTTL", "EXPIRETIME", "PEXPIRETIME"] {
        assert_eq!(db.int(&[command, "k"]).await, -2, "{}", command);
    }
    assert_eq!(db.check("an expired record is not a problem").headers, 1, "the record is still stored");
    // The clock put back shows the key again: hiding removes nothing.
    db.clock.set(T0 + 99_999);
    assert_eq!(db.get("k").await.as_deref(), Some("v"));
}

#[tokio::test]
async fn each_command_of_the_expire_family_counts_in_its_own_unit() {
    let db = Db::new();
    let seconds = (T0 / 1000) as i64;
    let cases: [(&str, String, u64); 4] = [
        ("EXPIRE", "7".to_string(), T0 + 7_000),
        ("PEXPIRE", "7".to_string(), T0 + 7),
        ("EXPIREAT", (seconds + 9).to_string(), (seconds as u64 + 9) * 1000),
        ("PEXPIREAT", (T0 + 1234).to_string(), T0 + 1234),
    ];
    for (command, argument, at) in cases {
        let key = format!("key-{}", command);
        db.ok(&["SET", &key, "v"]).await;
        assert_eq!(db.int(&[command, "missing", &argument]).await, 0, "{}: no key", command);
        assert_eq!(db.int(&[command, &key, &argument]).await, 1, "{}", command);
        assert_eq!(db.expires_at(&key).await, at as i64, "{}", command);
        // Again with the same time: still 1.
        assert_eq!(db.int(&[command, &key, &argument]).await, 1, "{}", command);
        assert_eq!(db.expires_at(&key).await, at as i64, "{}", command);
        // Lower case, as the name of every command.
        assert_eq!(db.int(&[&command.to_lowercase(), &key, &argument]).await, 1, "{}", command);
    }
    // PERSIST takes the time away, once.
    assert_eq!(db.int(&["PERSIST", "key-EXPIRE"]).await, 1);
    assert_eq!(db.int(&["PERSIST", "key-EXPIRE"]).await, 0);
    assert_eq!(db.int(&["PERSIST", "missing"]).await, 0);
    assert_eq!(db.pttl("key-EXPIRE").await, -1);
    db.advance(1_000_000);
    assert_eq!(db.get("key-EXPIRE").await.as_deref(), Some("v"));
    assert_eq!(db.get("key-PEXPIRE").await, None);
}

#[tokio::test]
async fn the_conditions_of_expire_are_those_of_redis() {
    let db = Db::new();
    // (option, key has a time of 100 s, new time in seconds, set?)
    let cases = [
        ("NX", false, 50, true),
        ("NX", true, 50, false),
        ("XX", false, 50, false),
        ("XX", true, 50, true),
        // Without a time a key lives for ever: nothing is greater, and
        // anything is less.
        ("GT", false, 50, false),
        ("GT", true, 50, false),
        ("GT", true, 100, false),
        ("GT", true, 101, true),
        ("LT", false, 50, true),
        ("LT", true, 150, false),
        ("LT", true, 100, false),
        ("LT", true, 99, true),
    ];
    for (index, (option, has_time, new, set)) in cases.into_iter().enumerate() {
        let context = format!("case {}: {} has_time={} new={}", index, option, has_time, new);
        let key = format!("k{}", index);
        db.ok(&["SET", &key, "v"]).await;
        if has_time {
            assert_eq!(db.int(&["EXPIRE", &key, "100"]).await, 1, "{}", context);
        }
        let before = db.pttl(&key).await;
        assert_eq!(db.int(&["EXPIRE", &key, &new.to_string(), option]).await, i64::from(set), "{}", context);
        let expected = if set { new * 1000 } else { before };
        assert_eq!(db.pttl(&key).await, expected, "{}", context);
        // The option in lower case, and on each sibling command.
        let lower = option.to_lowercase();
        assert_eq!(db.int(&["PEXPIRE", &key, &(new * 1000).to_string(), &lower]).await, i64::from(set && option != "NX" && option != "GT" && option != "LT"), "{}", context);
    }

    // XX with GT or LT is allowed and means both.
    db.ok(&["SET", "both", "v"]).await;
    assert_eq!(db.int(&["EXPIRE", "both", "10", "XX", "LT"]).await, 0, "no time yet: XX fails");
    assert_eq!(db.int(&["EXPIRE", "both", "10"]).await, 1);
    assert_eq!(db.int(&["EXPIRE", "both", "5", "XX", "LT"]).await, 1);
    assert_eq!(db.int(&["EXPIRE", "both", "7", "LT", "XX"]).await, 0);
    assert_eq!(db.int(&["EXPIRE", "both", "7", "XX", "GT"]).await, 1);
    assert_eq!(db.pttl("both").await, 7000);

    // A condition that fails on a time in the past deletes nothing.
    assert_eq!(db.int(&["EXPIRE", "both", "-1", "NX"]).await, 0);
    assert_eq!(db.int(&["EXPIRE", "both", "-1", "GT"]).await, 0);
    assert_eq!(db.get("both").await.as_deref(), Some("v"));
    // LT with a time in the past holds, and deletes.
    assert_eq!(db.int(&["EXPIRE", "both", "-1", "LT"]).await, 1);
    assert_eq!(db.get("both").await, None);

    for command in ["EXPIRE", "PEXPIRE", "EXPIREAT", "PEXPIREAT"] {
        for options in [vec!["NX", "XX"], vec!["NX", "GT"], vec!["LT", "NX"], vec!["XX", "NX", "GT"]] {
            let mut args = vec![command, "k0", "10"];
            args.extend(options);
            assert_eq!(
                db.error(&args).await,
                "ERR NX and XX, GT or LT options at the same time are not compatible",
                "{:?}",
                args
            );
        }
        assert_eq!(
            db.error(&[command, "k0", "10", "GT", "LT"]).await,
            "ERR GT and LT options at the same time are not compatible"
        );
        assert_eq!(db.error(&[command, "k0", "10", "SOON"]).await, "ERR Unsupported option SOON");
        assert_eq!(db.error(&[command, "k0", "ten"]).await, NOT_AN_INTEGER);
        assert_eq!(db.error(&[command, "k0", "1.5"]).await, NOT_AN_INTEGER);
        assert_eq!(db.error(&[command, "k0", "99999999999999999999"]).await, NOT_AN_INTEGER);
        // The options are checked before the time, as in Redis.
        assert_eq!(db.error(&[command, "k0", "ten", "SOON"]).await, "ERR Unsupported option SOON");
        let arity = format!("ERR wrong number of arguments for '{}' command", command.to_lowercase());
        assert_eq!(db.error(&[command, "k0"]).await, arity);
        assert_eq!(db.error(&[command]).await, arity);
    }
    for command in ["TTL", "PTTL", "EXPIRETIME", "PEXPIRETIME", "PERSIST"] {
        let arity = format!("ERR wrong number of arguments for '{}' command", command.to_lowercase());
        assert_eq!(db.error(&[command]).await, arity);
        assert_eq!(db.error(&[command, "a", "b"]).await, arity);
    }
}

#[tokio::test]
async fn a_time_that_has_passed_deletes_the_key_at_once() {
    let db = Db::small();
    let past_seconds = (T0 / 1000 - 1).to_string();
    let past_ms = (T0 - 1).to_string();
    let now_ms = T0.to_string();
    let cases: Vec<Vec<&str>> = vec![
        vec!["EXPIRE", "0"],
        vec!["EXPIRE", "-1"],
        vec!["EXPIRE", "-9223372036854775"],
        vec!["PEXPIRE", "0"],
        vec!["PEXPIRE", "-9223372036854775808"],
        vec!["EXPIREAT", "0"],
        vec!["EXPIREAT", "-5"],
        vec!["EXPIREAT", &past_seconds],
        vec!["PEXPIREAT", &past_ms],
        // The time is reached when the clock shows it.
        vec!["PEXPIREAT", &now_ms],
        vec!["PEXPIREAT", "-1"],
    ];
    for (index, case) in cases.iter().enumerate() {
        for kind in TYPES {
            let context = format!("{:?} on a {}", case, kind);
            let key = format!("{}-{}", kind, index);
            // Large enough to be stored per element.
            db.fill(kind, &key, 9).await;
            assert_eq!(db.int(&[case[0], &key, case[1]]).await, 1, "{}", context);
            assert_eq!(db.int(&["EXISTS", &key]).await, 0, "{}", context);
            assert_eq!(db.int(&[case[0], &key, case[1]]).await, 0, "{}: the key is gone", context);
        }
    }
    // Deleted, not hidden: nothing is left of any of them, elements included.
    let report = db.check("after deleting by expiry");
    assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));
    let counters = db.storage.format2_counters().unwrap();
    assert_eq!(counters.teardowns, (cases.len() * COLLECTIONS.len()) as u64);
    assert_eq!(counters.conversions, counters.teardowns);
    // No expiry time was ever stored, so the database is marked as before.
    assert_eq!(db.storage.format(), marker(2, 2));
}

#[tokio::test]
async fn times_that_cannot_be_counted_are_refused_as_in_redis() {
    let db = Db::new();
    db.ok(&["SET", "k", "v"]).await;
    let invalid = |command: &str| format!("ERR invalid expire time in '{}' command", command);
    let max = i64::MAX.to_string();
    let min = i64::MIN.to_string();
    let too_many_seconds = (i64::MAX / 1000 + 1).to_string();
    let too_few_seconds = (i64::MIN / 1000 - 1).to_string();
    let most_seconds = (i64::MAX / 1000).to_string();
    let most_relative_ms = (i64::MAX - T0 as i64).to_string();
    let one_too_many_ms = (i64::MAX - T0 as i64 + 1).to_string();

    // Seconds that do not fit in milliseconds, and a relative time that
    // passes the end of time when the clock is added.
    for key in ["k", "missing"] {
        assert_eq!(db.error(&["EXPIRE", key, &max]).await, invalid("expire"), "{}", key);
        assert_eq!(db.error(&["EXPIRE", key, &too_many_seconds]).await, invalid("expire"), "{}", key);
        assert_eq!(db.error(&["EXPIRE", key, &too_few_seconds]).await, invalid("expire"), "{}", key);
        assert_eq!(db.error(&["EXPIRE", key, &min]).await, invalid("expire"), "{}", key);
        assert_eq!(db.error(&["EXPIRE", key, &most_seconds]).await, invalid("expire"), "{}", key);
        assert_eq!(db.error(&["PEXPIRE", key, &max]).await, invalid("pexpire"), "{}", key);
        assert_eq!(db.error(&["PEXPIRE", key, &one_too_many_ms]).await, invalid("pexpire"), "{}", key);
        assert_eq!(db.error(&["EXPIREAT", key, &too_many_seconds]).await, invalid("expireat"), "{}", key);
        assert_eq!(db.error(&["EXPIREAT", key, &min]).await, invalid("expireat"), "{}", key);
    }
    assert_eq!(db.pttl("k").await, -1, "a refused command changes nothing");

    // The largest times that can be counted are taken.
    assert_eq!(db.int(&["PEXPIRE", "k", &most_relative_ms]).await, 1);
    assert_eq!(db.expires_at("k").await, i64::MAX);
    assert_eq!(db.int(&["PEXPIREAT", "k", &max]).await, 1);
    assert_eq!(db.expires_at("k").await, i64::MAX);
    assert_eq!(db.int(&["EXPIREAT", "k", &most_seconds]).await, 1);
    assert_eq!(db.expires_at("k").await, i64::MAX / 1000 * 1000);
    assert_eq!(db.int(&["EXPIRETIME", "k"]).await, i64::MAX / 1000);
    assert_eq!(db.int(&["PTTL", "k"]).await, i64::MAX / 1000 * 1000 - T0 as i64);
    assert_eq!(db.get("k").await.as_deref(), Some("v"));

    // SET, SETEX, PSETEX and GETEX take only times above zero.
    for bad in ["0", "-1", &min] {
        for option in ["EX", "PX", "EXAT", "PXAT"] {
            assert_eq!(db.error(&["SET", "k", "new", option, bad]).await, invalid("set"), "{} {}", option, bad);
            assert_eq!(db.error(&["GETEX", "k", option, bad]).await, invalid("getex"), "{} {}", option, bad);
        }
        assert_eq!(db.error(&["SETEX", "k", bad, "new"]).await, invalid("setex"), "{}", bad);
        assert_eq!(db.error(&["PSETEX", "k", bad, "new"]).await, invalid("psetex"), "{}", bad);
    }
    assert_eq!(db.error(&["SET", "k", "new", "EX", &too_many_seconds]).await, invalid("set"));
    assert_eq!(db.error(&["SET", "k", "new", "EXAT", &too_many_seconds]).await, invalid("set"));
    assert_eq!(db.error(&["SET", "k", "new", "EX", &most_seconds]).await, invalid("set"), "overflows with the clock");
    assert_eq!(db.error(&["SET", "k", "new", "PX", &max]).await, invalid("set"));
    assert_eq!(db.error(&["SET", "missing", "new", "PX", &one_too_many_ms]).await, invalid("set"));
    assert_eq!(db.error(&["SETEX", "k", &too_many_seconds, "new"]).await, invalid("setex"));
    assert_eq!(db.error(&["SETEX", "k", &most_seconds, "new"]).await, invalid("setex"));
    assert_eq!(db.error(&["PSETEX", "k", &max, "new"]).await, invalid("psetex"));
    assert_eq!(db.error(&["GETEX", "k", "EX", &too_many_seconds]).await, invalid("getex"));
    assert_eq!(db.error(&["GETEX", "missing", "PX", &max]).await, invalid("getex"));
    for not_a_number in ["", "x", "1.0", "+1", "01", " 1", "99999999999999999999"] {
        assert_eq!(db.error(&["SET", "k", "new", "EX", not_a_number]).await, NOT_AN_INTEGER, "{:?}", not_a_number);
        assert_eq!(db.error(&["SETEX", "k", not_a_number, "new"]).await, NOT_AN_INTEGER, "{:?}", not_a_number);
        assert_eq!(db.error(&["PSETEX", "k", not_a_number, "new"]).await, NOT_AN_INTEGER, "{:?}", not_a_number);
        assert_eq!(db.error(&["GETEX", "k", "PXAT", not_a_number]).await, NOT_AN_INTEGER, "{:?}", not_a_number);
    }
    assert_eq!(db.get("k").await.as_deref(), Some("v"), "none of the refused commands set the key");
    assert_eq!(db.get("missing").await, None);
    // The largest that can be counted.
    db.ok(&["SET", "k", "new", "PX", &most_relative_ms]).await;
    assert_eq!(db.expires_at("k").await, i64::MAX);
    db.ok(&["SET", "k", "new", "PXAT", &max]).await;
    assert_eq!(db.expires_at("k").await, i64::MAX);
}

// ---------------------------------------------------------------------------
// SET options, SETEX, PSETEX, GETEX, GETDEL
// ---------------------------------------------------------------------------

#[tokio::test]
async fn set_takes_the_options_that_give_a_key_a_time_to_live() {
    let db = Db::new();
    let seconds = T0 / 1000;
    db.ok(&["SET", "a", "1", "EX", "10"]).await;
    assert_eq!(db.expires_at("a").await, (T0 + 10_000) as i64);
    db.ok(&["SET", "a", "2", "PX", "10"]).await;
    assert_eq!(db.expires_at("a").await, (T0 + 10) as i64);
    db.ok(&["SET", "a", "3", "EXAT", &(seconds + 20).to_string()]).await;
    assert_eq!(db.expires_at("a").await, ((seconds + 20) * 1000) as i64);
    db.ok(&["SET", "a", "4", "PXAT", &(T0 + 77).to_string()]).await;
    assert_eq!(db.expires_at("a").await, (T0 + 77) as i64);
    // Lower case, and the same option twice: the last one counts.
    db.ok(&["set", "a", "5", "ex", "1", "eX", "30"]).await;
    assert_eq!(db.pttl("a").await, 30_000);

    // A plain SET clears the time; KEEPTTL keeps it.
    db.ok(&["SET", "a", "6", "KEEPTTL"]).await;
    assert_eq!(db.get("a").await.as_deref(), Some("6"));
    assert_eq!(db.pttl("a").await, 30_000);
    db.ok(&["SET", "a", "7"]).await;
    assert_eq!(db.pttl("a").await, -1);
    db.ok(&["SET", "a", "8", "KEEPTTL"]).await;
    assert_eq!(db.pttl("a").await, -1, "KEEPTTL keeps having none");
    db.ok(&["SET", "fresh", "v", "KEEPTTL"]).await;
    assert_eq!(db.pttl("fresh").await, -1);
    // SET with only GET, NX or XX clears the time as well.
    db.ok(&["SET", "a", "9", "PX", "500"]).await;
    assert_eq!(db.run(&["SET", "a", "10", "GET"]).await, bulk("9"));
    assert_eq!(db.pttl("a").await, -1);
    db.ok(&["SET", "a", "11", "PX", "500"]).await;
    db.ok(&["SET", "a", "12", "XX"]).await;
    assert_eq!(db.pttl("a").await, -1);

    // KEEPTTL keeps the time of a value of another type that SET replaces.
    db.fill("list", "l", 3).await;
    assert_eq!(db.int(&["PEXPIRE", "l", "4000"]).await, 1);
    db.ok(&["SET", "l", "now a string", "KEEPTTL"]).await;
    assert_eq!(db.run(&["TYPE", "l"]).await, bulk("string"));
    assert_eq!(db.pttl("l").await, 4000);

    // With NX, XX and GET.
    assert_eq!(db.run(&["SET", "a", "x", "NX", "EX", "5"]).await, Response::Null);
    assert_eq!(db.pttl("a").await, -1, "nothing was set, so no time either");
    db.ok(&["SET", "b", "x", "EX", "5", "NX"]).await;
    assert_eq!(db.pttl("b").await, 5000);
    assert_eq!(db.run(&["SET", "c", "x", "XX", "EX", "5"]).await, Response::Null);
    assert_eq!(db.get("c").await, None);
    db.ok(&["SET", "b", "y", "XX", "PX", "7"]).await;
    assert_eq!(db.pttl("b").await, 7);
    assert_eq!(db.run(&["SET", "b", "z", "GET", "EX", "9", "XX"]).await, bulk("y"));
    assert_eq!(db.pttl("b").await, 9000);
    assert_eq!(db.run(&["SET", "b", "zz", "KEEPTTL", "GET"]).await, bulk("z"));
    assert_eq!(db.pttl("b").await, 9000);
    assert_eq!(db.run(&["SET", "d", "new", "GET", "NX", "PX", "3"]).await, Response::Null);
    assert_eq!((db.get("d").await.as_deref(), db.pttl("d").await), (Some("new"), 3));
    // GET on another type: an error, and neither the value nor the time is set.
    db.fill("list", "l2", 2).await;
    assert_eq!(db.error(&["SET", "l2", "v", "GET", "EX", "5"]).await, WRONGTYPE);
    assert_eq!(db.run(&["TYPE", "l2"]).await, bulk("list"));
    assert_eq!(db.pttl("l2").await, -1);

    // What is not a valid combination, as Redis judges it: syntax first,
    // then the value of the time.
    for args in [
        vec!["SET", "k", "v", "EX"],
        vec!["SET", "k", "v", "NX", "PX"],
        vec!["SET", "k", "v", "EX", "10", "PX", "10"],
        vec!["SET", "k", "v", "EX", "10", "EXAT", "10"],
        vec!["SET", "k", "v", "PXAT", "10", "PX", "10"],
        vec!["SET", "k", "v", "EX", "10", "KEEPTTL"],
        vec!["SET", "k", "v", "KEEPTTL", "PXAT", "10"],
        vec!["SET", "k", "v", "NX", "XX", "EX", "10"],
        vec!["SET", "k", "v", "EX", "10", "20"],
        vec!["SET", "k", "v", "PERSIST"],
        vec!["SET", "k", "v", "EX", "ten", "PX", "ten"],
        vec!["SET", "k", "v", "EX", "0", "KEEPTTL"],
        vec!["SET", "k", "v", "EX", "NX"],
    ] {
        let expected = if args == ["SET", "k", "v", "EX", "NX"] { NOT_AN_INTEGER } else { SYNTAX };
        assert_eq!(db.error(&args).await, expected, "{:?}", args);
    }
    assert_eq!(db.get("k").await, None);
}

#[tokio::test]
async fn set_with_a_time_that_has_passed_leaves_no_key() {
    let db = Db::small();
    let past = (T0 - 1).to_string();
    let now = T0.to_string();
    let past_seconds = (T0 / 1000 - 1).to_string();
    // On nothing, on a string, on a collection stored per element.
    db.ok(&["SET", "nothing", "v", "PXAT", &past]).await;
    assert_eq!(db.get("nothing").await, None);
    db.ok(&["SET", "s", "old"]).await;
    db.ok(&["SET", "s", "new", "EXAT", &past_seconds]).await;
    assert_eq!(db.int(&["EXISTS", "s"]).await, 0);
    db.fill("hash", "h", 9).await;
    assert_eq!(db.run(&["SET", "h", "new", "PXAT", &now]).await, Response::Ok);
    assert_eq!(db.run(&["TYPE", "h"]).await, bulk("none"));
    // With GET the old value is the reply; with a condition that fails
    // nothing happens.
    db.ok(&["SET", "g", "old"]).await;
    assert_eq!(db.run(&["SET", "g", "new", "PXAT", &past, "NX"]).await, Response::Null);
    assert_eq!(db.get("g").await.as_deref(), Some("old"));
    assert_eq!(db.run(&["SET", "g", "new", "PXAT", &past, "GET"]).await, bulk("old"));
    assert_eq!(db.get("g").await, None);
    let report = db.check("after SET with times that had passed");
    assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));
    assert_eq!(db.storage.format(), marker(2, 2), "no expiry time was stored");
}

#[tokio::test]
async fn setex_psetex_getex_and_getdel() {
    let db = Db::new();
    db.ok(&["SETEX", "a", "10", "v"]).await;
    assert_eq!((db.get("a").await.as_deref(), db.pttl("a").await), (Some("v"), 10_000));
    db.ok(&["PSETEX", "a", "10", "a value with spaces"]).await;
    assert_eq!((db.get("a").await.as_deref(), db.pttl("a").await), (Some("a value with spaces"), 10));
    // They replace a value of any type.
    db.fill("set", "s", 3).await;
    db.ok(&["SETEX", "s", "1", "v"]).await;
    assert_eq!(db.run(&["TYPE", "s"]).await, bulk("string"));
    for (command, name) in [("SETEX", "setex"), ("PSETEX", "psetex")] {
        let arity = format!("ERR wrong number of arguments for '{}' command", name);
        assert_eq!(db.error(&[command, "a", "10"]).await, arity);
        assert_eq!(db.error(&[command, "a", "10", "v", "more"]).await, arity);
    }

    // GETEX
    db.ok(&["SET", "g", "v"]).await;
    assert_eq!(db.run(&["GETEX", "g"]).await, bulk("v"));
    assert_eq!(db.pttl("g").await, -1);
    assert_eq!(db.run(&["GETEX", "g", "EX", "10"]).await, bulk("v"));
    assert_eq!(db.pttl("g").await, 10_000);
    assert_eq!(db.run(&["GETEX", "g"]).await, bulk("v"));
    assert_eq!(db.pttl("g").await, 10_000, "GETEX without an option leaves the time");
    assert_eq!(db.run(&["GETEX", "g", "px", "10"]).await, bulk("v"));
    assert_eq!(db.pttl("g").await, 10);
    assert_eq!(db.run(&["GETEX", "g", "EXAT", &(T0 / 1000 + 3).to_string()]).await, bulk("v"));
    assert_eq!(db.expires_at("g").await, ((T0 / 1000 + 3) * 1000) as i64);
    assert_eq!(db.run(&["GETEX", "g", "PXAT", &(T0 + 5).to_string()]).await, bulk("v"));
    assert_eq!(db.expires_at("g").await, (T0 + 5) as i64);
    assert_eq!(db.run(&["GETEX", "g", "PERSIST"]).await, bulk("v"));
    assert_eq!(db.pttl("g").await, -1);
    assert_eq!(db.run(&["GETEX", "g", "persist"]).await, bulk("v"));
    assert_eq!(db.run(&["GETEX", "missing", "EX", "10"]).await, Response::Null);
    assert_eq!(db.int(&["EXISTS", "missing"]).await, 0);
    // A time that has passed: the value is the reply, and the key is gone.
    assert_eq!(db.run(&["GETEX", "g", "PXAT", &T0.to_string()]).await, bulk("v"));
    assert_eq!(db.get("g").await, None);
    db.fill("list", "l", 2).await;
    assert_eq!(db.error(&["GETEX", "l", "EX", "10"]).await, WRONGTYPE);
    assert_eq!(db.error(&["GETEX", "l"]).await, WRONGTYPE);
    assert_eq!(db.pttl("l").await, -1);
    for args in [
        vec!["GETEX", "a", "EX"],
        vec!["GETEX", "a", "EX", "10", "PX", "10"],
        vec!["GETEX", "a", "PERSIST", "EX", "10"],
        vec!["GETEX", "a", "EX", "10", "PERSIST"],
        vec!["GETEX", "a", "KEEPTTL"],
        vec!["GETEX", "a", "10"],
    ] {
        assert_eq!(db.error(&args).await, SYNTAX, "{:?}", args);
    }
    assert_eq!(db.error(&["GETEX"]).await, "ERR wrong number of arguments for 'getex' command");

    // GETDEL
    db.ok(&["SET", "d", "v", "EX", "100"]).await;
    assert_eq!(db.run(&["GETDEL", "d"]).await, bulk("v"));
    assert_eq!(db.run(&["GETDEL", "d"]).await, Response::Null);
    assert_eq!(db.int(&["EXISTS", "d"]).await, 0);
    assert_eq!(db.error(&["GETDEL", "l"]).await, WRONGTYPE);
    assert_eq!(db.int(&["LLEN", "l"]).await, 2);
    assert_eq!(db.error(&["GETDEL"]).await, "ERR wrong number of arguments for 'getdel' command");
    assert_eq!(db.error(&["GETDEL", "a", "b"]).await, "ERR wrong number of arguments for 'getdel' command");
    db.check("after the string commands");
}

#[tokio::test]
async fn the_line_protocol_has_the_expiry_commands_and_set_has_no_options_there() {
    let db = Db::new();
    let line = |text: &str| Request::parse(text);
    let run = |request: diskdb::Result<Request>| async { db.executor.execute(request.unwrap()).await.unwrap() };
    assert_eq!(run(line("SETEX k 10 a value with  spaces")).await, Response::Ok);
    // A line's value is the rest of the line, joined with single spaces.
    #[cfg(not(feature = "c_parser"))]
    assert_eq!(db.get("k").await.as_deref(), Some("a value with spaces"));
    assert_eq!(run(line("ttl k")).await, Response::Integer(10));
    assert_eq!(run(line("PEXPIRE k 1500 XX")).await, Response::Integer(1));
    assert_eq!(run(line("PTTL k")).await, Response::Integer(1500));
    assert_eq!(run(line("PERSIST k")).await, Response::Integer(1));
    assert_eq!(run(line("EXPIREAT k 1700000100")).await, Response::Integer(1));
    assert_eq!(run(line("EXPIRETIME k")).await, Response::Integer(1_700_000_100));
    assert_eq!(run(line("PEXPIRETIME k")).await, Response::Integer(1_700_000_100_000));
    assert_eq!(run(line("PSETEX p 250 v")).await, Response::Ok);
    assert_eq!(run(line("GETEX p PERSIST")).await, bulk("v"));
    assert_eq!(run(line("GETEX p PX 100")).await, bulk("v"));
    assert_eq!(run(line("PTTL p")).await, Response::Integer(100));
    assert_eq!(run(line("GETDEL p")).await, bulk("v"));
    assert_eq!(run(line("GETDEL p")).await, Response::Null);
    assert!(line("EXPIRE k").is_err());
    assert!(line("SETEX k 10").is_err());
    // In a line everything after the key is the value of SET.
    #[cfg(not(feature = "c_parser"))]
    {
        assert_eq!(run(line("SET s v EX 10")).await, Response::Ok);
        assert_eq!(db.get("s").await.as_deref(), Some("v EX 10"));
        assert_eq!(db.pttl("s").await, -1);
    }
}

// ---------------------------------------------------------------------------
// The other commands and a key with an expiry time
// ---------------------------------------------------------------------------

/// Commands that change the value at `key`, which holds a `kind` made by
/// [`Db::fill`], and leave a value there. The last ones take a collection
/// across the threshold of the per-element encoding.
fn writes_that_keep_the_value(kind: &str, key: &str) -> Vec<Vec<String>> {
    let command = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<String>>();
    let many = |head: &[&str], pairs: bool| {
        let mut args = command(head);
        for i in 0..12 {
            if pairs {
                args.push(format!("{}", 100 + i));
            }
            args.push(format!("more{:02}", i));
        }
        args
    };
    match kind {
        "string" => vec![command(&["APPEND", key, "-more"]), command(&["SETNX", key, "ignored"]), command(&["STRLEN", key])],
        "json" => vec![command(&["JSON.SET", key, "$", "{\"changed\":true}"])],
        "list" => vec![
            command(&["LPUSH", key, "head"]),
            command(&["RPUSH", key, "tail"]),
            command(&["LPOP", key]),
            command(&["RPOP", key]),
            many(&["RPUSH", key], false),
            command(&["LPOP", key, "3"]),
        ],
        "set" => vec![
            command(&["SADD", key, "new"]),
            command(&["SREM", key, "new"]),
            many(&["SADD", key], false),
            command(&["SREM", key, "more00"]),
        ],
        "hash" => vec![
            command(&["HSET", key, "new", "v"]),
            command(&["HDEL", key, "new"]),
            many(&["HSET", key], true),
            command(&["HDEL", key, "100"]),
        ],
        "zset" => vec![
            command(&["ZADD", key, "5", "new"]),
            command(&["ZREM", key, "new"]),
            many(&["ZADD", key], true),
            command(&["ZREM", key, "more00"]),
        ],
        "stream" => {
            let mut all = vec![command(&["XADD", key, "1000-0", "f", "v"])];
            all.extend((0..12).map(|i| vec!["XADD".to_string(), key.to_string(), format!("2000-{}", i), "f".to_string(), "v".to_string()]));
            all
        }
        other => panic!("no such type: {}", other),
    }
}

#[tokio::test]
async fn a_write_to_a_live_value_keeps_its_expiry_time() {
    let db = Db::small();
    let at = (T0 + 60_000) as i64;
    for kind in TYPES {
        let key = format!("the-{}", kind);
        db.fill(kind, &key, 2).await;
        assert_eq!(db.int(&["PEXPIREAT", &key, &at.to_string()]).await, 1, "{}", kind);
        for args in writes_that_keep_the_value(kind, &key) {
            let reply = db.run(&args).await;
            assert!(!matches!(reply, Response::Error(_)), "{:?}: {:?}", args, reply);
            assert_eq!(db.expires_at(&key).await, at, "after {:?}", args);
            db.advance(1);
        }
        assert_eq!(db.run(&["TYPE", &key]).await, bulk(kind), "{}", kind);
    }
    // INCR and its siblings.
    db.ok(&["SET", "n", "10", "PXAT", &at.to_string()]).await;
    for (args, value) in [(vec!["INCR", "n"], 11), (vec!["DECR", "n"], 10), (vec!["INCRBY", "n", "5"], 15), (vec!["DECRBY", "n", "20"], -5)] {
        assert_eq!(db.int(&args).await, value);
        assert_eq!(db.expires_at("n").await, at, "after {:?}", args);
    }
    // The collections were converted with their times, and each still
    // expires at its time, elements and all.
    let report = db.check("with expiry times on every type");
    assert_eq!(report.per_element_collections, COLLECTIONS.len() as u64);
    assert!(report.elements >= 50, "{:?}", report.elements);
    db.reopen_check_expired_at(at).await;
}

impl Db {
    /// Reopen, move the clock to `at`, and expect an empty database that a
    /// sweep leaves with no record at all.
    async fn reopen_check_expired_at(self, at: i64) {
        let db = self.reopen();
        assert!(db.int(&["DBSIZE"]).await > 0);
        db.clock.set(at as u64 - 1);
        assert!(db.int(&["DBSIZE"]).await > 0);
        db.clock.set(at as u64);
        assert_eq!(db.int(&["DBSIZE"]).await, 0);
        let swept = db.sweep_all(3).await;
        assert!(swept.removed > 0 && swept.failed == 0, "{:?}", swept);
        let report = db.check("after sweeping everything");
        assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));
    }
}

#[tokio::test]
async fn commands_that_replace_a_value_clear_its_expiry_time_and_the_rest_do_not_touch_it() {
    let db = Db::small();
    // SET, MSET and the Storage methods replace: no time afterwards.
    for kind in TYPES {
        for replace in ["SET", "MSET", "Storage::set"] {
            let key = format!("{}-{}", kind, replace);
            db.fill(kind, &key, 9).await;
            assert_eq!(db.int(&["EXPIRE", &key, "100"]).await, 1);
            match replace {
                "SET" => db.ok(&["SET", &key, "v"]).await,
                "MSET" => db.ok(&["MSET", &key, "v", "other", "v"]).await,
                _ => db.storage.set(&key, diskdb::data_types::DataType::String("v".to_string())).await.unwrap(),
            }
            assert_eq!(db.pttl(&key).await, -1, "{} over a {}", replace, kind);
            assert_eq!(db.get(&key).await.as_deref(), Some("v"));
        }
    }
    // A key that is deleted and made again starts without a time.
    db.ok(&["SET", "again", "v", "EX", "100"]).await;
    assert_eq!(db.int(&["DEL", "again"]).await, 1);
    assert_eq!(db.int(&["RPUSH", "again", "a"]).await, 1);
    assert_eq!(db.pttl("again").await, -1);
    // A collection that a command empties is deleted, time and all.
    db.fill("set", "emptied", 2).await;
    assert_eq!(db.int(&["EXPIRE", "emptied", "100"]).await, 1);
    assert_eq!(db.int(&["SREM", "emptied", "e0000", "e0001"]).await, 2);
    assert_eq!(db.pttl("emptied").await, -2);
    assert_eq!(db.int(&["SADD", "emptied", "x"]).await, 1);
    assert_eq!(db.pttl("emptied").await, -1);
    // Reads, and writes that fail, change nothing.
    db.fill("hash", "h", 9).await;
    assert_eq!(db.int(&["PEXPIRE", "h", "5000"]).await, 1);
    for args in [vec!["HGETALL", "h"], vec!["HSCAN", "h", "0"], vec!["TYPE", "h"], vec!["EXISTS", "h"], vec!["LPUSH", "h", "x"], vec!["GET", "h"], vec!["INCR", "h"]] {
        db.run(&args).await;
        assert_eq!(db.pttl("h").await, 5000, "after {:?}", args);
    }
    db.check("after replacing");
}

/// What every read command answers for a key that does not exist.
fn reads_of_a_missing_key(key: &str) -> Vec<(Vec<&str>, Response)> {
    let empty = || Response::Array(vec![]);
    let cursor_end = || Response::Array(vec![bulk("0"), Response::Array(vec![])]);
    vec![
        (vec!["GET", key], Response::Null),
        (vec!["STRLEN", key], Response::Integer(0)),
        (vec!["MGET", key, key], Response::Array(vec![Response::Null, Response::Null])),
        (vec!["LRANGE", key, "0", "-1"], empty()),
        (vec!["LLEN", key], Response::Integer(0)),
        (vec!["SMEMBERS", key], empty()),
        (vec!["SISMEMBER", key, "e0000"], Response::Integer(0)),
        (vec!["SCARD", key], Response::Integer(0)),
        (vec!["SSCAN", key, "0"], cursor_end()),
        (vec!["HGET", key, "e0000"], Response::Null),
        (vec!["HMGET", key, "e0000", "x"], Response::Array(vec![Response::Null, Response::Null])),
        (vec!["HGETALL", key], empty()),
        (vec!["HLEN", key], Response::Integer(0)),
        (vec!["HEXISTS", key, "e0000"], Response::Integer(0)),
        (vec!["HSCAN", key, "0"], cursor_end()),
        (vec!["ZRANGE", key, "0", "-1", "WITHSCORES"], empty()),
        (vec!["ZSCORE", key, "e0000"], Response::Null),
        (vec!["ZCARD", key], Response::Integer(0)),
        (vec!["ZSCAN", key, "0"], cursor_end()),
        (vec!["XRANGE", key, "-", "+"], empty()),
        (vec!["XLEN", key], Response::Integer(0)),
        (vec!["JSON.GET", key, "$"], Response::Null),
        (vec!["TYPE", key], bulk("none")),
        (vec!["EXISTS", key, key], Response::Integer(0)),
        (vec!["TTL", key], Response::Integer(-2)),
        (vec!["PTTL", key], Response::Integer(-2)),
        (vec!["EXPIRETIME", key], Response::Integer(-2)),
        (vec!["PEXPIRETIME", key], Response::Integer(-2)),
    ]
}

#[tokio::test]
async fn an_expired_key_is_absent_to_every_read_of_every_type() {
    let db = Db::small();
    for kind in TYPES {
        for size in [2, 30] {
            let key = format!("{}-{}", kind, size);
            db.fill(kind, &key, size).await;
            assert_eq!(db.int(&["PEXPIRE", &key, "1000"]).await, 1);
        }
    }
    db.ok(&["SET", "stays", "v"]).await;
    assert_eq!(db.int(&["DBSIZE"]).await, 15);
    db.advance(1000);
    assert_eq!(db.int(&["DBSIZE"]).await, 1);
    for kind in TYPES {
        for size in [2, 30] {
            let key = format!("{}-{}", kind, size);
            for (args, expected) in reads_of_a_missing_key(&key) {
                assert_eq!(db.run(&args).await, expected, "{:?}", args);
            }
            // The Storage methods read the system clock, which is long
            // past the test's.
            assert!(db.storage.get(&key).await.unwrap().is_none(), "{}", key);
            assert!(!db.storage.exists(&key).await.unwrap(), "{}", key);
            assert_eq!(db.storage.get_type(&key).await.unwrap(), None, "{}", key);
        }
    }
    assert_eq!(db.run(&["MGET", "string-2", "stays"]).await, Response::Array(vec![Response::Null, bulk("v")]));
    assert_eq!(db.int(&["EXISTS", "string-2", "stays", "list-30"]).await, 1);
    // Reading removed nothing.
    let report = db.check("expired and not removed");
    assert_eq!(report.headers, 15);
    assert_eq!(report.per_element_collections, 5);
    // A reopened database, and a backup of it, hide the same keys.
    let backup = match db.run(&["BACKUP", "with-expired"]).await {
        Response::String(Some(path)) => PathBuf::from(path),
        other => panic!("BACKUP: {:?}", other),
    };
    let db = db.reopen();
    assert_eq!(db.int(&["DBSIZE"]).await, 1);
    let copy = RocksDBStorage::with_options(&backup, &db.options).unwrap();
    let copy = CommandExecutor::with_clock(Arc::new(copy), db.clock.clone());
    assert_eq!(copy.execute(Request::DbSize).await.unwrap(), Response::Integer(1));
    assert_eq!(copy.execute(Request::Get { key: "string-2".to_string() }).await.unwrap(), Response::Null);
    db.clock.set(T0);
    assert_eq!(copy.execute(Request::DbSize).await.unwrap(), Response::Integer(15), "the backup has the keys and their times");
}

/// Commands that write to `key` when nothing is there, each with its reply
/// and the type the key has afterwards (`none` if it made nothing).
fn writes_to_a_missing_key(key: &str) -> Vec<(Vec<&str>, Response, &'static str)> {
    vec![
        (vec!["SET", key, "v"], Response::Ok, "string"),
        (vec!["SET", key, "v", "NX"], Response::Ok, "string"),
        (vec!["SET", key, "v", "XX"], Response::Null, "none"),
        (vec!["SET", key, "v", "GET"], Response::Null, "string"),
        (vec!["SET", key, "v", "KEEPTTL"], Response::Ok, "string"),
        (vec!["SET", key, "v", "EX", "10"], Response::Ok, "string"),
        (vec!["SETNX", key, "v"], Response::Integer(1), "string"),
        (vec!["SETEX", key, "10", "v"], Response::Ok, "string"),
        (vec!["PSETEX", key, "10", "v"], Response::Ok, "string"),
        (vec!["MSET", key, "v"], Response::Ok, "string"),
        (vec!["APPEND", key, "abc"], Response::Integer(3), "string"),
        (vec!["INCR", key], Response::Integer(1), "string"),
        (vec!["DECRBY", key, "5"], Response::Integer(-5), "string"),
        (vec!["GETEX", key, "EX", "10"], Response::Null, "none"),
        (vec!["GETEX", key, "PERSIST"], Response::Null, "none"),
        (vec!["GETDEL", key], Response::Null, "none"),
        (vec!["LPUSH", key, "a"], Response::Integer(1), "list"),
        (vec!["RPUSH", key, "a", "b"], Response::Integer(2), "list"),
        (vec!["LPOP", key], Response::Null, "none"),
        (vec!["RPOP", key, "2"], Response::Null, "none"),
        (vec!["SADD", key, "a"], Response::Integer(1), "set"),
        (vec!["SREM", key, "e0000"], Response::Integer(0), "none"),
        (vec!["HSET", key, "f", "v"], Response::Integer(1), "hash"),
        (vec!["HDEL", key, "e0000"], Response::Integer(0), "none"),
        (vec!["ZADD", key, "1", "m"], Response::Integer(1), "zset"),
        (vec!["ZREM", key, "e0000"], Response::Integer(0), "none"),
        (vec!["XADD", key, "1-1", "f", "v"], bulk("1-1"), "stream"),
        (vec!["JSON.SET", key, "$", "[1]"], Response::Ok, "json"),
        (vec!["JSON.DEL", key, "$"], Response::Integer(0), "none"),
        (vec!["DEL", key], Response::Integer(0), "none"),
        (vec!["EXPIRE", key, "10"], Response::Integer(0), "none"),
        (vec!["PEXPIREAT", key, "1"], Response::Integer(0), "none"),
        (vec!["PERSIST", key], Response::Integer(0), "none"),
    ]
}

#[tokio::test]
async fn a_write_to_an_expired_key_starts_from_nothing_and_leaves_nothing_of_the_old_value() {
    let db = Db::small();
    let mut expired_collections = 0;
    let cases = writes_to_a_missing_key("k").len();
    for old in TYPES {
        // Small enough to be inline, and large enough to be per element.
        for size in [2, 40] {
            for case in 0..cases {
                let key = format!("{}-{}-{}", old, size, case);
                let (args, reply, kind) = writes_to_a_missing_key(&key).swap_remove(case);
                let context = format!("{:?} on an expired {} of {}", args, old, size);
                db.fill(old, &key, size).await;
                assert_eq!(db.int(&["PEXPIRE", &key, "50"]).await, 1, "{}", context);
                db.advance(50);
                if size > 4 && COLLECTIONS.contains(&old) {
                    expired_collections += 1;
                }

                assert_eq!(db.run(&args).await, reply, "{}", context);
                assert_eq!(db.run(&["TYPE", &key]).await, bulk(kind), "{}", context);
                // No time is inherited from the old value.
                let ttl = db.pttl(&key).await;
                let sets_a_time = args.contains(&"EX") && args[0] == "SET" || args[0] == "SETEX" || args[0] == "PSETEX";
                match (kind, sets_a_time) {
                    ("none", _) => assert_eq!(ttl, -2, "{}", context),
                    (_, true) => assert!(ttl > 0, "{}: {}", context, ttl),
                    (_, false) => assert_eq!(ttl, -1, "{}", context),
                }
                // Nothing of the old value is left: only what the command
                // made, which is never more than two elements.
                assert_eq!(db.int(&["DEL", &key]).await, i64::from(kind != "none"), "{}", context);
            }
        }
    }
    let report = db.check("after writing over expired values");
    assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0), "something was left behind");
    let counters = db.storage.format2_counters().unwrap();
    assert_eq!(counters.conversions, expired_collections, "every large collection was stored per element");
    assert_eq!(counters.teardowns, expired_collections, "and every one of them was torn down by the write that found it");
}

#[tokio::test]
async fn del_removes_an_expired_key_without_counting_it() {
    let db = Db::small();
    db.fill("zset", "gone", 30).await;
    db.fill("zset", "here", 30).await;
    assert_eq!(db.int(&["EXPIRE", "gone", "1"]).await, 1);
    assert_eq!(db.int(&["EXPIRE", "here", "100"]).await, 1);
    db.advance(1000);
    assert_eq!(db.int(&["DEL", "gone", "here", "missing"]).await, 1);
    let report = db.check("after DEL");
    assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));
}

// ---------------------------------------------------------------------------
// The sweeper
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_sweep_removes_expired_keys_of_every_type_and_counts_them() {
    let db = Db::small();
    // Of every type: one that expires soon, small and large; one that
    // expires late; one that never does. Keys that sort before, between
    // and after the reserved namespace, the empty key included.
    let mut expired = 0;
    for kind in TYPES {
        for size in [1, 3, 500] {
            db.fill(kind, &format!("soon-{}-{}", kind, size), size).await;
            assert_eq!(db.int(&["PEXPIRE", &format!("soon-{}-{}", kind, size), "1000"]).await, 1);
            expired += 1;
        }
        db.fill(kind, &format!("late-{}", kind), 30).await;
        assert_eq!(db.int(&["PEXPIRE", &format!("late-{}", kind), "100000"]).await, 1);
        db.fill(kind, &format!("never-{}", kind), 30).await;
    }
    db.ok(&["SET", "", "the empty key", "PX", "1000"]).await;
    db.ok(&["SET", "\u{1}low", "v", "PX", "1000"]).await;
    db.ok(&["SET", "\u{7f}é-high", "v", "PX", "1000"]).await;
    expired += 3;
    let live = 2 * TYPES.len() as i64;
    assert_eq!(db.int(&["DBSIZE"]).await, live + expired);
    let before = db.check("before");
    assert_eq!(before.headers, (live + expired) as u64);
    let teardowns_before = db.storage.format2_counters().unwrap().teardowns;

    // Nothing has expired yet: a whole walk removes nothing.
    let report = db.sweep_all(7).await;
    assert_eq!((report.scanned, report.removed, report.failed), (before.headers, 0, 0));
    let stats = db.executor.metrics().expiry_stats();
    assert_eq!((stats.expired_keys, stats.passes, stats.keys_scanned), (0, 1, before.headers));
    assert_eq!(stats.keys_with_expiry, Some((expired + TYPES.len() as i64) as u64));
    assert_eq!(stats.sweep_runs, before.headers.div_ceil(7));

    db.advance(1000);
    assert_eq!(db.int(&["DBSIZE"]).await, live);
    // A walk in steps of five keys, each step going on where the last ended.
    let report = db.sweep_all(5).await;
    assert_eq!((report.scanned, report.removed, report.failed), (before.headers, expired as u64, 0));
    let stats = db.executor.metrics().expiry_stats();
    assert_eq!(stats.expired_keys, expired as u64);
    assert_eq!(stats.passes, 2);
    assert_eq!(stats.keys_with_expiry, Some(TYPES.len() as u64), "the late keys are what is left with a time");
    assert_eq!(stats.errors, 0);

    // Removed, with every element of the large collections.
    let after = db.check("after");
    assert_eq!(after.headers, live as u64);
    assert_eq!(after.per_element_collections, 2 * COLLECTIONS.len() as u64);
    assert_eq!(after.elements, before.elements - after_removed_elements(), "{:?} -> {:?}", before.elements, after.elements);
    let counters = db.storage.format2_counters().unwrap();
    assert_eq!(counters.teardowns - teardowns_before, COLLECTIONS.len() as u64, "one teardown for each large collection");
    assert_eq!(db.int(&["DBSIZE"]).await, live);
    for kind in TYPES {
        assert_eq!(db.run(&["TYPE", &format!("late-{}", kind)]).await, bulk(kind));
        assert_eq!(db.run(&["TYPE", &format!("never-{}", kind)]).await, bulk(kind));
    }
    assert_eq!(db.int(&["LLEN", "never-list"]).await, 30);

    // INFO and the metrics endpoint show the counters.
    let info = match db.run(&["INFO", "expiry"]).await {
        Response::String(Some(text)) => text,
        other => panic!("INFO: {:?}", other),
    };
    assert!(info.starts_with("# Expiry\r\n"), "{}", info);
    for line in [
        "expire_sweeper:off".to_string(),
        format!("expired_keys:{}", expired),
        "expire_sweep_passes:2".to_string(),
        format!("expire_sweep_keys_scanned:{}", 2 * before.headers),
        "expire_sweep_skipped_clock_jumps:0".to_string(),
        "expire_sweep_errors:0".to_string(),
        format!("keys_with_expiry_at_last_pass:{}", TYPES.len()),
    ] {
        assert!(info.contains(&format!("\r\n{}\r\n", line)), "{:?} is not in {}", line, info);
    }
    let stats_section = match db.run(&["INFO", "stats"]).await {
        Response::String(Some(text)) => text,
        other => panic!("INFO: {:?}", other),
    };
    assert!(stats_section.contains(&format!("\r\nexpired_keys:{}\r\n", expired)), "{}", stats_section);
    let prometheus = db.executor.metrics().prometheus(&db.storage.stats());
    for line in [
        format!("diskdb_expired_keys_total {}", expired),
        "diskdb_expire_sweep_passes_total 2".to_string(),
        "diskdb_expire_sweep_clock_skips_total 0".to_string(),
        format!("diskdb_keys_with_expiry_at_last_pass {}", TYPES.len()),
        "diskdb_expire_sweeper_enabled 0".to_string(),
        "diskdb_command_calls_total{cmd=\"pexpire\"}".to_string(),
    ] {
        assert!(prometheus.contains(&format!("\n{}", line)), "{:?} is not in the metrics", line);
    }
    let commands = match db.run(&["INFO", "commandstats"]).await {
        Response::String(Some(text)) => text,
        other => panic!("INFO: {:?}", other),
    };
    assert!(commands.contains(&format!("cmdstat_pexpire:calls={},", 4 * TYPES.len())), "{}", commands);
}

/// The element records of the three collections of each type that
/// [`a_sweep_removes_expired_keys_of_every_type_and_counts_them`] lets
/// expire: only those of 500 elements are stored per element, and a
/// sorted set stores each member twice.
fn after_removed_elements() -> u64 {
    500 * (COLLECTIONS.len() as u64 + 1)
}

#[tokio::test]
async fn a_sweep_rests_while_no_key_has_an_expiry_time() {
    let db = Db::new();
    for i in 0..20 {
        db.ok(&["SET", &format!("k{:02}", i), "v"]).await;
    }
    let first = db.executor.sweep_expired(100).await.unwrap();
    assert_eq!((first.scanned, first.removed, first.finished_pass, first.idle), (20, 0, true, false));
    // The walk found no key with a time, and none has been written since:
    // nothing is read.
    for _ in 0..3 {
        let idle = db.executor.sweep_expired(100).await.unwrap();
        assert_eq!(idle, SweepReport { idle: true, ..SweepReport::default() });
    }
    assert_eq!(db.executor.metrics().expiry_stats().sweep_runs, 1);
    // Writes without a time do not wake it.
    db.ok(&["SET", "k00", "w"]).await;
    assert_eq!(db.int(&["RPUSH", "l", "a"]).await, 1);
    assert!(db.executor.sweep_expired(100).await.unwrap().idle);
    // The first time does, and the key is removed once it has expired.
    assert_eq!(db.int(&["PEXPIRE", "k07", "10"]).await, 1);
    let awake = db.executor.sweep_expired(100).await.unwrap();
    assert_eq!((awake.scanned, awake.removed, awake.idle), (21, 0, false));
    db.advance(10);
    let swept = db.executor.sweep_expired(100).await.unwrap();
    assert_eq!((swept.scanned, swept.removed, swept.finished_pass), (21, 1, true));
    // That walk still saw a key with a time, so one more walk runs before
    // the sweeper rests again.
    assert!(!db.executor.sweep_expired(100).await.unwrap().idle);
    assert!(db.executor.sweep_expired(100).await.unwrap().idle);
    // A time written in the middle of a walk, behind it, is not missed.
    for i in 0..20 {
        db.ok(&["SET", &format!("k{:02}", i), "v"]).await;
    }
    db.ok(&["SET", "zzz", "v", "PX", "1000000"]).await;
    assert_eq!(db.int(&["PERSIST", "zzz"]).await, 1);
    let part = db.executor.sweep_expired(15).await.unwrap();
    assert_eq!((part.scanned, part.finished_pass), (15, false));
    db.ok(&["SET", "k01", "v", "PX", "5"]).await;
    db.advance(5);
    let rest = db.executor.sweep_expired(100).await.unwrap();
    assert!(rest.finished_pass && rest.removed == 0, "{:?}", rest);
    let again = db.executor.sweep_expired(100).await.unwrap();
    assert_eq!((again.idle, again.removed), (false, 1), "the walk begins again because a time was written during it");
    // A budget of zero looks at nothing.
    assert_eq!(db.executor.sweep_expired(0).await.unwrap(), SweepReport::default());
    db.check("after sweeping");
}

#[tokio::test]
async fn a_sweep_leaves_a_key_that_was_written_again_and_keys_it_cannot_name() {
    let db = Db::small();
    for i in 0..10 {
        db.ok(&["SET", &format!("k{}", i), "v", "PX", "100"]).await;
    }
    db.advance(100);
    // Written again after expiring: live values, some with a new time.
    db.ok(&["SET", "k3", "new"]).await;
    db.ok(&["SET", "k4", "new", "PX", "100"]).await;
    assert_eq!(db.int(&["RPUSH", "k5", "a", "b", "c", "d", "e", "f"]).await, 6);
    let report = db.sweep_all(4).await;
    assert_eq!((report.removed, report.failed), (7, 0));
    assert_eq!(db.get("k3").await.as_deref(), Some("new"));
    assert_eq!(db.get("k4").await.as_deref(), Some("new"));
    assert_eq!(db.int(&["LLEN", "k5"]).await, 6);
    assert_eq!(db.int(&["DBSIZE"]).await, 3);

    // A database of format 1 has nothing to sweep.
    let one = Db::with(StorageOptions { new_database_format: 1, ..StorageOptions::default() });
    one.ok(&["SET", "k", "v"]).await;
    assert_eq!(one.executor.sweep_expired(100).await.unwrap(), SweepReport::default());
}

fn sweeper_settings() -> SweeperSettings {
    SweeperSettings {
        interval: Duration::from_millis(100),
        budget: 1000,
        max_clock_jump: Duration::from_secs(10),
        clock_hold: Duration::from_secs(300),
    }
}

#[tokio::test]
async fn the_sweeper_removes_nothing_while_the_clock_has_jumped_forward() {
    let db = Db::small();
    for kind in TYPES {
        db.fill(kind, kind, 30).await;
        assert_eq!(db.int(&["EXPIRE", kind, "3600"]).await, 1);
    }
    let headers = TYPES.len() as u64;
    let mut sweeper = SweepLoop::new(db.executor.clone(), sweeper_settings(), Duration::ZERO);
    let mut monotonic = Duration::ZERO;
    // One tick: both clocks move by the interval.
    let tick = |db: &Db, monotonic: &mut Duration, wall_ms: u64, real_ms: u64| {
        db.advance(wall_ms);
        *monotonic += Duration::from_millis(real_ms);
        *monotonic
    };

    // Time passes as it should: the sweeper sweeps, and finds nothing.
    for _ in 0..5 {
        let turn = sweeper.turn(tick(&db, &mut monotonic, 100, 100)).await;
        assert!(matches!(turn, SweepTurn::Swept(report) if report.removed == 0 && report.scanned == headers), "{:?}", turn);
    }

    // The system clock jumps two hours ahead; 100 ms have really passed.
    // Every key now looks expired to every command, and the sweeper must
    // not act on it.
    let turn = sweeper.turn(tick(&db, &mut monotonic, 7_200_000, 100)).await;
    assert_eq!(turn, SweepTurn::SkippedForTheClock);
    assert_eq!(db.int(&["DBSIZE"]).await, 0, "the keys are hidden while the clock is wrong");
    for _ in 0..50 {
        assert_eq!(sweeper.turn(tick(&db, &mut monotonic, 100, 100)).await, SweepTurn::SkippedForTheClock);
    }
    let stats = db.executor.metrics().expiry_stats();
    assert_eq!((stats.clock_skips, stats.expired_keys, stats.sweep_runs), (51, 0, 5));
    assert_eq!(db.check("during the jump").headers, headers, "nothing was removed");

    // The clock is corrected: the keys are back, all of them whole, and
    // the sweeper sweeps again at once.
    db.clock.set(db.clock.now_ms() - 7_200_000);
    let turn = sweeper.turn(tick(&db, &mut monotonic, 100, 100)).await;
    assert!(matches!(turn, SweepTurn::Swept(report) if report.removed == 0), "{:?}", turn);
    assert_eq!(db.int(&["DBSIZE"]).await, headers as i64);
    assert_eq!(db.int(&["LLEN", "list"]).await, 30);
    assert_eq!(db.int(&["XLEN", "stream"]).await, 30);
    assert!(db.pttl("hash").await > 3_590_000);

    // A second jump that is not corrected: refused for the hold time, then
    // the new time is accepted and the keys, which have expired by it, go.
    assert_eq!(sweeper.turn(tick(&db, &mut monotonic, 7_200_000, 100)).await, SweepTurn::SkippedForTheClock);
    for _ in 0..2999 {
        assert_eq!(sweeper.turn(tick(&db, &mut monotonic, 100, 100)).await, SweepTurn::SkippedForTheClock);
    }
    assert_eq!(db.check("before the hold time is over").headers, headers);
    let turn = sweeper.turn(tick(&db, &mut monotonic, 100, 100)).await;
    assert!(matches!(turn, SweepTurn::Swept(report) if report.removed == headers), "{:?}", turn);
    let stats = db.executor.metrics().expiry_stats();
    assert_eq!((stats.clock_skips, stats.expired_keys), (51 + 3000, headers));
    let report = db.check("after the time was accepted");
    assert_eq!((report.headers, report.elements, report.directory_records), (0, 0, 0));

    // A clock that jumps backward is no danger and is not refused.
    db.ok(&["SET", "k", "v", "PX", "500"]).await;
    db.clock.set(db.clock.now_ms() - 86_400_000);
    let turn = sweeper.turn(tick(&db, &mut monotonic, 100, 100)).await;
    assert!(matches!(turn, SweepTurn::Swept(report) if report.removed == 0), "{:?}", turn);
    assert_eq!(db.get("k").await.as_deref(), Some("v"));
}

#[tokio::test]
async fn a_jump_within_the_bound_and_an_ordinary_expiry_are_swept() {
    let db = Db::new();
    db.ok(&["SET", "k", "v", "EX", "5"]).await;
    let mut sweeper = SweepLoop::new(db.executor.clone(), sweeper_settings(), Duration::from_secs(1000));
    // Nine seconds ahead of the 100 ms that passed: inside the 10 s bound.
    db.advance(9_100);
    let turn = sweeper.turn(Duration::from_millis(1_000_100)).await;
    assert!(matches!(turn, SweepTurn::Swept(report) if report.removed == 1), "{:?}", turn);
    assert_eq!(db.executor.metrics().expiry_stats().clock_skips, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_background_sweeper_runs_until_it_is_stopped() {
    let db = Db::small();
    let settings = SweeperSettings { interval: Duration::from_millis(10), budget: 50, ..SweeperSettings::default() };
    let sweeper = Sweeper::start(db.executor.clone(), settings).expect("the sweeper did not start");
    assert!(Sweeper::start(db.executor.clone(), settings).is_none(), "an executor has one sweeper");
    let stats = db.executor.metrics().expiry_stats();
    assert_eq!((stats.sweeper_interval_ms, stats.sweeper_budget), (10, 50));

    for i in 0..120 {
        db.ok(&["SET", &format!("string-{}", i), "v", "PX", "200"]).await;
    }
    db.fill("hash", "large", 300).await;
    assert_eq!(db.int(&["PEXPIRE", "large", "200"]).await, 1);
    db.ok(&["SET", "stays", "v"]).await;
    // 200 ms on the test's clock: far inside the bound of the clock guard.
    db.advance(200);
    let started = Instant::now();
    while db.executor.metrics().expiry_stats().expired_keys < 121 {
        assert!(started.elapsed() < DEADLINE, "the sweeper removed {:?} of 121 keys", db.executor.metrics().expiry_stats());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(db.get("stays").await.as_deref(), Some("v"));

    tokio::time::timeout(DEADLINE, sweeper.stop()).await.expect("the sweeper did not stop");
    let stopped = db.executor.metrics().expiry_stats();
    assert_eq!((stopped.sweeper_interval_ms, stopped.sweeper_budget, stopped.expired_keys), (0, 0, 121));
    let report = db.check("after the sweeper");
    assert_eq!((report.headers, report.elements, report.directory_records), (1, 0, 0));
    // Stopped: a key that expires now stays where it is.
    db.ok(&["SET", "late", "v", "PX", "1"]).await;
    db.advance(1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let later = db.executor.metrics().expiry_stats();
    assert_eq!((later.sweep_runs, later.expired_keys), (stopped.sweep_runs, 121));
    assert_eq!(db.check("after the stop").headers, 2);

    // Stopped, the executor can be given another; settings that turn the
    // sweeper off start none.
    let again = Sweeper::start(db.executor.clone(), settings).expect("a stopped sweeper can be replaced");
    tokio::time::timeout(DEADLINE, again.stop()).await.unwrap();
    assert!(Sweeper::start(db.executor.clone(), SweeperSettings { budget: 0, ..settings }).is_none());
    assert!(Sweeper::start(db.executor.clone(), SweeperSettings { interval: Duration::ZERO, ..settings }).is_none());
    // The database closes: nothing of the sweeper holds it open.
    let dir = db.dir.clone();
    let options = db.options.clone();
    drop(db);
    RocksDBStorage::with_options(dir.path().join("db"), &options).expect("the database was still open");
}

// ---------------------------------------------------------------------------
// The storage format marker
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_first_expiry_time_marks_the_database_as_format_version_3() {
    let db = Db::small();
    assert_eq!(db.storage.format(), marker(2, 2));
    // Everything but an expiry time leaves the marker as the first
    // format-2 release wrote it.
    for kind in TYPES {
        db.fill(kind, kind, 9).await;
    }
    assert_eq!(db.int(&["EXPIRE", "missing", "10"]).await, 0);
    assert_eq!(db.int(&["PERSIST", "string"]).await, 0);
    db.ok(&["SET", "string", "v", "KEEPTTL"]).await;
    assert_eq!(db.int(&["EXPIRE", "json", "0"]).await, 1, "a deletion stores no time");
    assert_eq!(db.storage.format(), marker(2, 2));
    let path = db.path();
    let dir = db.close();
    assert_eq!(stored_marker(&path), marker(2, 2));

    let db = Db::open(dir, StorageOptions::default(), Arc::new(ManualClock::new(T0)));
    assert_eq!(db.storage.format(), marker(2, 2));
    assert_eq!(db.int(&["EXPIRE", "hash", "100"]).await, 1);
    assert_eq!(db.storage.format(), marker(3, 2), "the first expiry time");
    let info = match db.run(&["INFO", "server"]).await {
        Response::String(Some(text)) => text,
        other => panic!("INFO: {:?}", other),
    };
    assert!(info.contains("\r\nstorage_format:2\r\n"), "the layout is still storage format 2: {}", info);
    db.storage.flush().await.unwrap();
    let dir = db.close();
    assert_eq!(stored_marker(&path), marker(3, 2));

    // It opens as before, stays marked, and is not marked back when the
    // last time is gone.
    let db = Db::open(dir, StorageOptions::default(), Arc::new(ManualClock::new(T0)));
    assert_eq!(db.storage.format(), marker(3, 2));
    assert_eq!(db.pttl("hash").await, 100_000);
    assert_eq!(db.int(&["HLEN", "hash"]).await, 9);
    assert_eq!(db.int(&["PERSIST", "hash"]).await, 1);
    db.ok(&["SET", "string", "v", "EX", "5"]).await;
    db.check("a database marked 3");
    let dir = db.close();
    assert_eq!(stored_marker(&path), marker(3, 2));
    drop(dir);
}

#[tokio::test]
async fn each_way_of_storing_a_time_marks_the_database() {
    let commands: Vec<Vec<&str>> = vec![
        vec!["EXPIRE", "k", "10"],
        vec!["PEXPIRE", "k", "10"],
        vec!["EXPIREAT", "k", "1800000000"],
        vec!["PEXPIREAT", "k", "1800000000000"],
        vec!["SET", "k", "v", "EX", "10"],
        vec!["SET", "k", "v", "PXAT", "1800000000000", "NX"],
        vec!["SETEX", "k", "10", "v"],
        vec!["PSETEX", "k", "10", "v"],
        vec!["GETEX", "k", "EX", "10"],
    ];
    for command in commands {
        let db = Db::new();
        if !command.contains(&"NX") {
            db.ok(&["SET", "k", "old"]).await;
        }
        assert_eq!(db.storage.format(), marker(2, 2), "{:?}", command);
        assert!(!matches!(db.run(&command).await, Response::Error(_)), "{:?}", command);
        assert_eq!(db.storage.format(), marker(3, 2), "{:?}", command);
        assert!(db.pttl("k").await > 0, "{:?}", command);
        db.storage.flush().await.unwrap();
        let path = db.path();
        let dir = db.close();
        assert_eq!(stored_marker(&path), marker(3, 2), "{:?}", command);
        drop(dir);
    }
}

#[tokio::test]
async fn expiry_is_refused_on_a_format_1_database_and_the_rest_answers() {
    let db = Db::with(StorageOptions { new_database_format: 1, ..StorageOptions::default() });
    assert_eq!(db.storage.format(), marker(1, 1));
    db.ok(&["SET", "k", "v"]).await;
    assert_eq!(db.int(&["RPUSH", "l", "a"]).await, 1);
    let refused = |what: &str| {
        format!(
            "ERR {} is not supported by this database: key expiry needs storage format 2 and this database is in \
             storage format 1 (`diskdb migrate --to 2` converts it)",
            what
        )
    };
    for (args, what) in [
        (vec!["EXPIRE", "k", "10"], "EXPIRE"),
        (vec!["PEXPIRE", "k", "10", "NX"], "PEXPIRE"),
        (vec!["EXPIREAT", "missing", "10"], "EXPIREAT"),
        (vec!["PEXPIREAT", "k", "10"], "PEXPIREAT"),
        (vec!["SET", "k", "new", "EX", "10"], "SET WITH EX"),
        (vec!["SET", "k", "new", "PXAT", "10", "GET"], "SET WITH PXAT"),
        (vec!["SETEX", "k", "10", "new"], "SETEX"),
        (vec!["PSETEX", "k", "10", "new"], "PSETEX"),
        (vec!["GETEX", "k", "PX", "10"], "GETEX WITH PX"),
    ] {
        assert_eq!(db.error(&args).await, refused(what), "{:?}", args);
    }
    assert_eq!(db.get("k").await.as_deref(), Some("v"), "a refused command sets nothing");
    // No key of a format-1 database has an expiry time, and the commands
    // that only ask or take one away say so.
    for command in ["TTL", "PTTL", "EXPIRETIME", "PEXPIRETIME"] {
        assert_eq!(db.int(&[command, "k"]).await, -1, "{}", command);
        assert_eq!(db.int(&[command, "l"]).await, -1, "{}", command);
        assert_eq!(db.int(&[command, "missing"]).await, -2, "{}", command);
    }
    assert_eq!(db.int(&["PERSIST", "k"]).await, 0);
    assert_eq!(db.run(&["GETEX", "k"]).await, bulk("v"));
    assert_eq!(db.run(&["GETEX", "k", "PERSIST"]).await, bulk("v"));
    assert_eq!(db.run(&["GETEX", "missing"]).await, Response::Null);
    assert_eq!(db.error(&["GETEX", "l"]).await, WRONGTYPE);
    db.ok(&["SET", "k", "kept", "KEEPTTL"]).await;
    assert_eq!(db.run(&["GETDEL", "k"]).await, bulk("kept"));
    assert_eq!(db.run(&["GETDEL", "k"]).await, Response::Null);
    assert_eq!(db.error(&["GETDEL", "l"]).await, WRONGTYPE);
    assert_eq!(db.int(&["EXISTS", "k", "l"]).await, 1);
    // Bad arguments are the same errors as in format 2.
    assert_eq!(db.error(&["SET", "k", "v", "EX", "0"]).await, "ERR invalid expire time in 'set' command");
    assert_eq!(db.error(&["EXPIRE", "k", "x"]).await, NOT_AN_INTEGER);
    assert_eq!(db.storage.format(), marker(1, 1));
}

// ---------------------------------------------------------------------------
// The model
// ---------------------------------------------------------------------------

/// A small deterministic generator (splitmix64).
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

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }

    fn chance(&mut self, of: u64) -> bool {
        self.below(of) == 0
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Str(String),
    List(VecDeque<String>),
    Set(BTreeSet<String>),
    Hash(BTreeMap<String, String>),
    ZSet(BTreeSet<String>),
    Json(String),
    Stream(u64),
}

impl Value {
    fn type_name(&self) -> &'static str {
        match self {
            Value::Str(_) => "string",
            Value::List(_) => "list",
            Value::Set(_) => "set",
            Value::Hash(_) => "hash",
            Value::ZSet(_) => "zset",
            Value::Json(_) => "json",
            Value::Stream(_) => "stream",
        }
    }
}

/// Redis's rules for the commands the model test generates, on values kept
/// in memory. Written from the documentation of the commands, not from the
/// code under test.
#[derive(Default)]
struct Model {
    now: u64,
    keys: BTreeMap<String, (Value, Option<u64>)>,
}

fn wrong_type() -> Response {
    Response::Error(WRONGTYPE.to_string())
}

impl Model {
    /// Forget `key` if its time has been reached, then look at it.
    fn live(&mut self, key: &str) -> Option<&mut (Value, Option<u64>)> {
        if matches!(self.keys.get(key), Some((_, Some(at))) if *at <= self.now) {
            self.keys.remove(key);
        }
        self.keys.get_mut(key)
    }

    fn live_count(&mut self) -> i64 {
        let now = self.now;
        self.keys.retain(|_, (_, at)| !matches!(at, Some(at) if *at <= now));
        self.keys.len() as i64
    }

    /// The absolute time of an option or of a command of the EXPIRE family.
    fn at(&self, unit: &str, value: i64) -> i64 {
        match unit {
            "EX" | "EXPIRE" => self.now as i64 + value * 1000,
            "PX" | "PEXPIRE" => self.now as i64 + value,
            "EXAT" | "EXPIREAT" => value * 1000,
            "PXAT" | "PEXPIREAT" => value,
            other => panic!("no such unit: {}", other),
        }
    }

    /// Run a command and return the reply Redis's rules give.
    fn run(&mut self, args: &[String]) -> Response {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let key = args.get(1).copied().unwrap_or("");
        let int = Response::Integer;
        match args[0] {
            "SET" => {
                let (mut nx, mut xx, mut get, mut keep, mut at) = (false, false, false, false, None);
                let mut next = 3;
                while next < args.len() {
                    match args[next] {
                        "NX" => nx = true,
                        "XX" => xx = true,
                        "GET" => get = true,
                        "KEEPTTL" => keep = true,
                        unit => {
                            at = Some(self.at(unit, args[next + 1].parse().unwrap()));
                            next += 1;
                        }
                    }
                    next += 1;
                }
                let now = self.now as i64;
                let existing = self.live(key).map(|(value, at)| (value.clone(), *at));
                let old = match (&existing, get) {
                    (_, false) => None,
                    (None, true) => Some(Response::Null),
                    (Some((Value::Str(old), _)), true) => Some(bulk(old)),
                    (Some(_), true) => return wrong_type(),
                };
                if (nx && existing.is_some()) || (xx && existing.is_none()) {
                    return old.unwrap_or(Response::Null);
                }
                match at {
                    Some(at) if at <= now => {
                        self.keys.remove(key);
                    }
                    _ => {
                        let expiry = match at {
                            Some(at) => Some(at as u64),
                            None if keep => existing.and_then(|(_, at)| at),
                            None => None,
                        };
                        self.keys.insert(key.to_string(), (Value::Str(args[2].to_string()), expiry));
                    }
                }
                old.unwrap_or(Response::Ok)
            }
            "SETEX" | "PSETEX" => {
                let at = self.at(if args[0] == "SETEX" { "EX" } else { "PX" }, args[2].parse().unwrap());
                self.keys.insert(key.to_string(), (Value::Str(args[3].to_string()), Some(at as u64)));
                Response::Ok
            }
            "SETNX" => match self.live(key) {
                Some(_) => int(0),
                None => {
                    self.keys.insert(key.to_string(), (Value::Str(args[2].to_string()), None));
                    int(1)
                }
            },
            "MSET" => {
                for pair in args[1..].chunks(2) {
                    self.keys.insert(pair[0].to_string(), (Value::Str(pair[1].to_string()), None));
                }
                Response::Ok
            }
            "GET" => match self.live(key) {
                None => Response::Null,
                Some((Value::Str(value), _)) => bulk(value),
                Some(_) => wrong_type(),
            },
            "GETDEL" => match self.live(key) {
                None => Response::Null,
                Some((Value::Str(value), _)) => {
                    let reply = bulk(value);
                    self.keys.remove(key);
                    reply
                }
                Some(_) => wrong_type(),
            },
            "GETEX" => {
                let now = self.now as i64;
                let at = match args.get(2) {
                    None => None,
                    Some(&"PERSIST") => Some(None),
                    Some(unit) => Some(Some(self.at(unit, args[3].parse().unwrap()))),
                };
                match self.live(key) {
                    None => Response::Null,
                    Some((Value::Str(value), expiry)) => {
                        let reply = bulk(value);
                        match at {
                            None => {}
                            Some(None) => *expiry = None,
                            Some(Some(at)) if at <= now => {
                                self.keys.remove(key);
                            }
                            Some(Some(at)) => *expiry = Some(at as u64),
                        }
                        reply
                    }
                    Some(_) => wrong_type(),
                }
            }
            "APPEND" => match self.live(key) {
                None => {
                    self.keys.insert(key.to_string(), (Value::Str(args[2].to_string()), None));
                    int(args[2].len() as i64)
                }
                Some((Value::Str(value), _)) => {
                    value.push_str(args[2]);
                    int(value.len() as i64)
                }
                Some(_) => wrong_type(),
            },
            "INCR" => match self.live(key) {
                None => {
                    self.keys.insert(key.to_string(), (Value::Str("1".to_string()), None));
                    int(1)
                }
                Some((Value::Str(value), _)) => match parse_integer(value) {
                    Some(number) => {
                        *value = (number + 1).to_string();
                        int(number + 1)
                    }
                    None => Response::Error("Value is not an integer".to_string()),
                },
                Some(_) => wrong_type(),
            },
            "RPUSH" => match self.live(key) {
                None => {
                    let items: VecDeque<String> = args[2..].iter().map(|item| item.to_string()).collect();
                    let len = items.len() as i64;
                    self.keys.insert(key.to_string(), (Value::List(items), None));
                    int(len)
                }
                Some((Value::List(items), _)) => {
                    items.extend(args[2..].iter().map(|item| item.to_string()));
                    int(items.len() as i64)
                }
                Some(_) => wrong_type(),
            },
            "LPOP" => match self.live(key) {
                None => Response::Null,
                Some((Value::List(items), _)) => {
                    let item = items.pop_front().expect("an empty list is no key");
                    if items.is_empty() {
                        self.keys.remove(key);
                    }
                    bulk(&item)
                }
                Some(_) => wrong_type(),
            },
            "LRANGE" => match self.live(key) {
                None => Response::Array(vec![]),
                Some((Value::List(items), _)) => Response::Array(items.iter().map(|item| bulk(item)).collect()),
                Some(_) => wrong_type(),
            },
            "SADD" | "ZADD" => {
                // `ZADD key score member ...`: only the members matter here.
                let members: Vec<&str> = if args[0] == "SADD" {
                    args[2..].to_vec()
                } else {
                    args[2..].chunks(2).map(|pair| pair[1]).collect()
                };
                let is_set = args[0] == "SADD";
                match self.live(key) {
                    None => {
                        let all: BTreeSet<String> = members.iter().map(|member| member.to_string()).collect();
                        let added = all.len() as i64;
                        self.keys.insert(key.to_string(), (if is_set { Value::Set(all) } else { Value::ZSet(all) }, None));
                        int(added)
                    }
                    Some((Value::Set(all), _)) if is_set => int(members.iter().filter(|member| all.insert(member.to_string())).count() as i64),
                    Some((Value::ZSet(all), _)) if !is_set => int(members.iter().filter(|member| all.insert(member.to_string())).count() as i64),
                    Some(_) => wrong_type(),
                }
            }
            "SREM" | "ZREM" => {
                let is_set = args[0] == "SREM";
                match self.live(key) {
                    None => int(0),
                    Some((Value::Set(all), _)) if is_set => {
                        let removed = args[2..].iter().filter(|member| all.remove(**member)).count() as i64;
                        if all.is_empty() {
                            self.keys.remove(key);
                        }
                        int(removed)
                    }
                    Some((Value::ZSet(all), _)) if !is_set => {
                        let removed = args[2..].iter().filter(|member| all.remove(**member)).count() as i64;
                        if all.is_empty() {
                            self.keys.remove(key);
                        }
                        int(removed)
                    }
                    Some(_) => wrong_type(),
                }
            }
            "SMEMBERS" => match self.live(key) {
                None => Response::Array(vec![]),
                Some((Value::Set(all), _)) => Response::Array(all.iter().map(|member| bulk(member)).collect()),
                Some(_) => wrong_type(),
            },
            "ZRANGE" => match self.live(key) {
                None => int(0),
                Some((Value::ZSet(all), _)) => int(all.len() as i64),
                Some(_) => wrong_type(),
            },
            "HSET" => match self.live(key) {
                None => {
                    let all: BTreeMap<String, String> =
                        args[2..].chunks(2).map(|pair| (pair[0].to_string(), pair[1].to_string())).collect();
                    let added = all.len() as i64;
                    self.keys.insert(key.to_string(), (Value::Hash(all), None));
                    int(added)
                }
                Some((Value::Hash(all), _)) => int(args[2..]
                    .chunks(2)
                    .filter(|pair| all.insert(pair[0].to_string(), pair[1].to_string()).is_none())
                    .count() as i64),
                Some(_) => wrong_type(),
            },
            "HDEL" => match self.live(key) {
                None => int(0),
                Some((Value::Hash(all), _)) => {
                    let removed = args[2..].iter().filter(|field| all.remove(**field).is_some()).count() as i64;
                    if all.is_empty() {
                        self.keys.remove(key);
                    }
                    int(removed)
                }
                Some(_) => wrong_type(),
            },
            "HGETALL" => match self.live(key) {
                None => Response::Array(vec![]),
                Some((Value::Hash(all), _)) => {
                    Response::Array(all.iter().flat_map(|(field, value)| [bulk(field), bulk(value)]).collect())
                }
                Some(_) => wrong_type(),
            },
            "XADD" => match self.live(key) {
                None => {
                    self.keys.insert(key.to_string(), (Value::Stream(1), None));
                    bulk(args[2])
                }
                Some((Value::Stream(entries), _)) => {
                    *entries += 1;
                    bulk(args[2])
                }
                Some(_) => wrong_type(),
            },
            "JSON.SET" => match self.live(key) {
                None => {
                    self.keys.insert(key.to_string(), (Value::Json(args[3].to_string()), None));
                    Response::Ok
                }
                Some((Value::Json(text), _)) => {
                    *text = args[3].to_string();
                    Response::Ok
                }
                Some(_) => wrong_type(),
            },
            "JSON.GET" => match self.live(key) {
                None => Response::Null,
                Some((Value::Json(text), _)) => bulk(text),
                Some(_) => wrong_type(),
            },
            "JSON.DEL" => match self.live(key) {
                None => int(0),
                Some((Value::Json(_), _)) => {
                    self.keys.remove(key);
                    int(1)
                }
                Some(_) => wrong_type(),
            },
            // The count of every collection, by one command each.
            "LLEN" | "SCARD" | "HLEN" | "ZCARD" | "XLEN" => match (args[0], self.live(key)) {
                (_, None) => int(0),
                ("LLEN", Some((Value::List(items), _))) => int(items.len() as i64),
                ("SCARD", Some((Value::Set(all), _))) => int(all.len() as i64),
                ("HLEN", Some((Value::Hash(all), _))) => int(all.len() as i64),
                ("ZCARD", Some((Value::ZSet(all), _))) => int(all.len() as i64),
                ("XLEN", Some((Value::Stream(entries), _))) => int(*entries as i64),
                _ => wrong_type(),
            },
            "DEL" => {
                let unique: BTreeSet<&str> = args[1..].iter().copied().collect();
                int(unique.into_iter().filter(|key| self.live(key).is_some() && self.keys.remove(*key).is_some()).count() as i64)
            }
            "EXISTS" => int(args[1..].iter().filter(|key| self.live(key).is_some()).count() as i64),
            "TYPE" => bulk(self.live(key).map_or("none", |(value, _)| value.type_name())),
            "DBSIZE" => int(self.live_count()),
            "EXPIRE" | "PEXPIRE" | "EXPIREAT" | "PEXPIREAT" => {
                let when = self.at(args[0], args[2].parse().unwrap());
                let now = self.now as i64;
                let Some((_, expiry)) = self.live(key) else {
                    return int(0);
                };
                let current = expiry.map(|at| at as i64);
                for option in &args[3..] {
                    let holds = match *option {
                        "NX" => current.is_none(),
                        "XX" => current.is_some(),
                        "GT" => current.is_some_and(|current| when > current),
                        "LT" => current.map_or(true, |current| when < current),
                        other => panic!("no such option: {}", other),
                    };
                    if !holds {
                        return int(0);
                    }
                }
                if when <= now {
                    self.keys.remove(key);
                } else {
                    *expiry = Some(when as u64);
                }
                int(1)
            }
            "TTL" | "PTTL" | "EXPIRETIME" | "PEXPIRETIME" => {
                let now = self.now;
                match self.live(key) {
                    None => int(-2),
                    Some((_, None)) => int(-1),
                    Some((_, Some(at))) => int(match args[0] {
                        "TTL" => (*at - now + 500) / 1000,
                        "PTTL" => *at - now,
                        "EXPIRETIME" => (*at + 500) / 1000,
                        _ => *at,
                    } as i64),
                }
            }
            "PERSIST" => match self.live(key) {
                Some((_, expiry)) if expiry.is_some() => {
                    *expiry = None;
                    int(1)
                }
                _ => int(0),
            },
            other => panic!("the model has no {}", other),
        }
    }
}

/// What the generator does next.
enum Step {
    Command(Vec<String>),
    Advance(u64),
    Sweep(usize),
    Reopen,
}

/// Twelve keys shared by every type, so that commands keep meeting values
/// of other types, expired values, and values with and without a time.
const MODEL_KEYS: usize = 12;

fn generate(rng: &mut Rng, now: u64, stream_id: &mut u64) -> Step {
    let key = |rng: &mut Rng| format!("k{}", rng.below(MODEL_KEYS as u64));
    let word = |rng: &mut Rng| rng.pick(&["a", "b", "c", "d", "e", "f", "g", "h", "7", "-3", "a longer value"]).to_string();
    let command = |parts: Vec<String>| Step::Command(parts);
    let text = |parts: &[&str]| parts.iter().map(|part| part.to_string()).collect::<Vec<String>>();
    // A time of one of the four kinds: mostly soon, sometimes already
    // passed (for the absolute kinds), sometimes far off.
    let time = |rng: &mut Rng, units: [&str; 4]| -> (String, String) {
        let unit = *rng.pick(&units);
        let ms: i64 = match rng.below(10) {
            0..=5 => 1 + rng.below(3_000) as i64,
            6..=7 => 1_000 + rng.below(60_000) as i64,
            8 => 1 + rng.below(1_000_000_000) as i64,
            _ => -(rng.below(5_000) as i64),
        };
        let relative_seconds = (ms / 1000).max(1);
        let value = match unit {
            "EX" => relative_seconds,
            "PX" => ms.max(1),
            "EXAT" | "EXPIREAT" => (now as i64 + ms) / 1000,
            "PXAT" | "PEXPIREAT" => now as i64 + ms,
            "EXPIRE" => ms / 1000,
            _ => ms,
        };
        (unit.to_string(), value.to_string())
    };
    // One to seven elements: with the thresholds of the test, collections
    // cross into the per-element encoding all the time.
    let several = |rng: &mut Rng, head: Vec<String>, pairs: bool| {
        let mut args = head;
        for _ in 0..1 + rng.below(7) {
            if pairs {
                args.push(rng.below(50).to_string());
            }
            args.push(format!("m{}", rng.below(20)));
        }
        args
    };
    match rng.below(100) {
        0..=7 => Step::Advance(match rng.below(10) {
            0..=4 => 1 + rng.below(10),
            5..=8 => 100 + rng.below(3_000),
            _ => 10_000 + rng.below(100_000),
        }),
        8..=10 => Step::Sweep(1 + rng.below(20) as usize),
        11 if rng.chance(8) => Step::Reopen,
        11..=18 => {
            let mut args = vec!["SET".to_string(), key(rng), word(rng)];
            if rng.chance(2) {
                if rng.chance(4) {
                    args.push("KEEPTTL".to_string());
                } else {
                    let (unit, value) = time(rng, ["EX", "PX", "EXAT", "PXAT"]);
                    args.extend([unit, value]);
                }
            }
            if rng.chance(4) {
                args.push(rng.pick(&["NX", "XX"]).to_string());
            }
            if rng.chance(4) {
                args.push("GET".to_string());
            }
            command(args)
        }
        19..=20 => {
            let (unit, value) = time(rng, ["EX", "PX", "EX", "PX"]);
            command(vec![if unit == "EX" { "SETEX" } else { "PSETEX" }.to_string(), key(rng), value, word(rng)])
        }
        21 => command(vec!["SETNX".to_string(), key(rng), word(rng)]),
        22 => command(vec!["MSET".to_string(), key(rng), word(rng), key(rng), word(rng)]),
        23..=25 => command(text(&["GET", &key(rng)])),
        26 => command(text(&["GETDEL", &key(rng)])),
        27..=29 => {
            let mut args = text(&["GETEX", &key(rng)]);
            match rng.below(4) {
                0 => {}
                1 => args.push("PERSIST".to_string()),
                _ => {
                    let (unit, value) = time(rng, ["EX", "PX", "EXAT", "PXAT"]);
                    args.extend([unit, value]);
                }
            }
            command(args)
        }
        30..=31 => command(vec!["APPEND".to_string(), key(rng), word(rng)]),
        32..=33 => command(text(&["INCR", &key(rng)])),
        34..=37 => {
            let head = text(&["RPUSH", &key(rng)]);
            command(several(rng, head, false))
        }
        38..=39 => command(text(&["LPOP", &key(rng)])),
        40..=43 => {
            let head = text(&["SADD", &key(rng)]);
            command(several(rng, head, false))
        }
        44..=45 => {
            let head = text(&["SREM", &key(rng)]);
            command(several(rng, head, false))
        }
        46..=49 => {
            let head = text(&["HSET", &key(rng)]);
            command(several(rng, head, true))
        }
        50..=51 => {
            let head = text(&["HDEL", &key(rng)]);
            command(several(rng, head, false).into_iter().map(|arg| arg.replace('m', "")).collect())
        }
        52..=55 => {
            let head = text(&["ZADD", &key(rng)]);
            command(several(rng, head, true))
        }
        56..=57 => {
            let head = text(&["ZREM", &key(rng)]);
            command(several(rng, head, false))
        }
        58..=61 => {
            *stream_id += 1;
            command(text(&["XADD", &key(rng), &format!("{}-0", stream_id), "f", "v"]))
        }
        62..=63 => command(text(&["JSON.SET", &key(rng), "$", rng.pick(&["{\"a\":1}", "[1,2,3]", "7", "\"text\""])])),
        64 => command(text(&["JSON.GET", &key(rng), "$"])),
        65 => command(text(&["JSON.DEL", &key(rng), "$"])),
        66..=68 => command(text(&[*rng.pick(&["LLEN", "SCARD", "HLEN", "ZCARD", "XLEN"]), &key(rng)])),
        69..=70 => command(text(&["DEL", &key(rng), &key(rng)])),
        71..=72 => command(text(&["EXISTS", &key(rng), &key(rng), &key(rng)])),
        73..=74 => command(text(&["TYPE", &key(rng)])),
        75 => command(text(&["DBSIZE"])),
        76..=87 => {
            let (unit, value) = time(rng, ["EXPIRE", "PEXPIRE", "EXPIREAT", "PEXPIREAT"]);
            let mut args = vec![unit, key(rng), value];
            match rng.below(8) {
                0 => args.push("NX".to_string()),
                1 => args.push("XX".to_string()),
                2 => args.push("GT".to_string()),
                3 => args.push("LT".to_string()),
                4 => args.extend(text(&["XX", *rng.pick(&["GT", "LT"])])),
                _ => {}
            }
            command(args)
        }
        88..=95 => command(text(&[*rng.pick(&["TTL", "PTTL", "EXPIRETIME", "PEXPIRETIME"]), &key(rng)])),
        _ => command(text(&["PERSIST", &key(rng)])),
    }
}

/// Compare every key of the database with the model: type, expiry time and
/// contents.
async fn audit(db: &Db, model: &mut Model, context: &str) {
    for index in 0..MODEL_KEYS {
        let key = format!("k{}", index);
        let read: Vec<&str> = match model.live(&key).map(|(value, _)| value.clone()) {
            None => vec!["EXISTS", &key],
            Some(Value::Str(_)) => vec!["GET", &key],
            Some(Value::List(_)) => vec!["LRANGE", &key, "0", "-1"],
            Some(Value::Set(_)) => vec!["SMEMBERS", &key],
            Some(Value::Hash(_)) => vec!["HGETALL", &key],
            Some(Value::ZSet(_)) => vec!["ZCARD", &key],
            Some(Value::Json(_)) => vec!["JSON.GET", &key, "$"],
            Some(Value::Stream(_)) => vec!["XLEN", &key],
        };
        for args in [read, vec!["TYPE", &key], vec!["PEXPIRETIME", &key], vec!["PTTL", &key]] {
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            assert_eq!(db.run(&args).await, model.run(&args), "{}: audit {:?}", context, args);
        }
    }
    assert_eq!(db.int(&["DBSIZE"]).await, model.live_count(), "{}: DBSIZE", context);
    let report = db.check(context);
    assert!(report.headers >= model.keys.len() as u64, "{}: fewer records than live keys", context);
}

async fn run_model(seed: u64, steps: usize) -> (u64, u64, u64) {
    let mut db = Db::small();
    let mut model = Model { now: T0, keys: BTreeMap::new() };
    let mut rng = Rng(seed);
    let mut stream_id = 0;
    let mut history: VecDeque<String> = VecDeque::new();
    let (mut swept, mut expired_seen, mut wrong_types) = (0, 0, 0);
    for step in 0..steps {
        let context = format!("seed {} step {}", seed, step);
        match generate(&mut rng, model.now, &mut stream_id) {
            Step::Advance(ms) => {
                db.advance(ms);
                model.now += ms;
                history.push_back(format!("advance {}", ms));
            }
            Step::Sweep(budget) => {
                let report = db.executor.sweep_expired(budget).await.unwrap();
                assert_eq!(report.failed, 0, "{}", context);
                swept += report.removed;
                history.push_back(format!("sweep {} -> {:?}", budget, report));
            }
            Step::Reopen => {
                db = db.reopen();
                history.push_back("reopen".to_string());
            }
            Step::Command(args) => {
                let before = model.keys.len();
                let expected = model.run(&args);
                let live_now = model.live_count() as usize;
                expired_seen += (before.saturating_sub(live_now.max(model.keys.len()))) as u64;
                let reply = db.run(&args).await;
                if expected == wrong_type() {
                    wrong_types += 1;
                }
                // ZRANGE is not generated; ZCARD stands for the sorted set.
                history.push_back(format!("{:?} -> {:?}", args, reply));
                assert_eq!(
                    reply,
                    expected,
                    "{}: {:?} at {} replied {:?}, the model says {:?}\nbefore it:\n{}",
                    context,
                    args,
                    model.now,
                    reply,
                    expected,
                    history.iter().cloned().collect::<Vec<_>>().join("\n")
                );
            }
        }
        if history.len() > 40 {
            history.pop_front();
        }
        if step % 500 == 499 {
            audit(&db, &mut model, &context).await;
        }
    }
    audit(&db, &mut model, &format!("seed {} at the end", seed)).await;
    // A walk over everything leaves exactly the live keys, and of the
    // expired ones not one element.
    // Twice: the first walk goes on from wherever the sweeps of the run
    // left off, and ends at the last key.
    for _ in 0..2 {
        let last = db.sweep_all(1000).await;
        assert_eq!(last.failed, 0);
        swept += last.removed;
    }
    let live = model.live_count() as u64;
    let report = db.check("after the last sweep");
    assert_eq!(report.headers, live, "seed {}: records are left of expired keys", seed);
    let per_element: u64 = model
        .keys
        .values()
        .map(|(value, _)| match value {
            Value::List(items) => items.len() as u64,
            Value::Set(all) => all.len() as u64,
            Value::Hash(all) => all.len() as u64,
            Value::ZSet(all) => all.len() as u64,
            Value::Stream(entries) => *entries,
            Value::Str(_) | Value::Json(_) => 0,
        })
        .filter(|count| *count > 0)
        .count() as u64;
    assert!(report.per_element_collections <= per_element, "seed {}", seed);
    audit(&db, &mut model, &format!("seed {} after the last sweep", seed)).await;
    (swept, expired_seen, wrong_types)
}

#[tokio::test]
async fn the_database_matches_a_model_of_expiry() {
    let steps = std::env::var("DISKDB_EXPIRY_MODEL_STEPS").ok().and_then(|steps| steps.parse().ok()).unwrap_or(4000);
    let seeds: Vec<u64> = match std::env::var("DISKDB_EXPIRY_MODEL_SEED").ok().and_then(|seed| seed.parse().ok()) {
        Some(seed) => vec![seed],
        None => vec![1, 2, 3, 0xD15C_DB, 20_260_101, 77],
    };
    let mut swept = 0;
    let mut wrong_types = 0;
    for seed in &seeds {
        let (removed, _, wrong) = run_model(*seed, steps).await;
        swept += removed;
        wrong_types += wrong;
    }
    if seeds.len() > 1 && steps >= 4000 {
        // The run exercised what it exists to exercise.
        assert!(swept > 100, "the sweeps removed only {} keys", swept);
        assert!(wrong_types > 500, "only {} replies were WRONGTYPE", wrong_types);
    }
}

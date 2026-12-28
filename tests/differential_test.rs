//! Differential test: two engines are driven with the same seeded
//! pseudo-random stream of commands, and every reply and the final state must
//! be identical.
//!
//! `format1_matches_format2` compares storage format 1 with storage format 2,
//! twice per seed: once with format 2's default inline thresholds and once
//! with tiny ones, so that sets and hashes keep changing to the per-element
//! encoding, emptying, being torn down and being created again. After every
//! audit and every reopen the format-2 database is also run through its
//! consistency checker (the `verify` hook of [`EngineSpec`]).
//! The cursor commands (`HSCAN`, `SSCAN`, `ZSCAN`) are compared exactly,
//! cursor included: both formats walk a collection in the same order and end
//! each call at the same element. Every generated one is followed to the end
//! of its walk, every audit walks every key with each of them, and a whole
//! walk must return exactly what one read of the collection returns
//! ([`Harness::walk`]).
//! `format1_matches_format1` runs the same commands on two format-1
//! databases: it is the control that proves the generator, the clock and the
//! comparison, and it checks that the generator still covers what it should.
//!
//! A failure prints the seed, the index of the failing command, the command,
//! both replies and the commands before it. To replay one seed:
//!
//! ```text
//! DISKDB_DIFF_SEED=<seed> cargo test --offline --test differential_test \
//!     format1_matches_format2 -- --nocapture
//! ```
//!
//! Environment:
//!
//! | Variable | Meaning |
//! |---|---|
//! | `DISKDB_DIFF_SEED` | Run only this seed (decimal or `0x` hex). |
//! | `DISKDB_DIFF_STEPS` | Commands per seed (default 3000). |
//! | `DISKDB_DIFF_EXTRA_SEEDS` | Run this many more seeds after the fixed ones. |
//! | `DISKDB_DIFF_ORDER` | `any` (default) or `exact`; see [`ReplyOrder`]. Only for `format1_matches_format1`. |
//!
//! `format1_matches_format2` runs format 2 with its default settings
//! (`Format2Tuning::default()`). The two
//! `format1_matches_format2_under_every_setting_*` tests run it with no
//! settings, with each setting switched the other way, and with settings
//! that change at every reopen, on one seed per variant; with
//! `DISKDB_DIFF_EXTRA_SEEDS=n` on `1 + n / 10` seeds per variant.
//!
//! The command stream is a pure function of the seed: it never looks at a
//! reply, and command `i` is the same however many steps are run.

use async_trait::async_trait;
use diskdb::clock::{Clock, ManualClock};
use diskdb::commands::CommandExecutor;
use diskdb::config::SyncMode;
use diskdb::data_types::{parse_stream_range, DataType, XAddId};
use diskdb::protocol::{
    GetExpiry, RangeLimit, Request, Response, ScoreBound, ScoreRange, SetCondition, SetExpiry, SlowlogAction, TtlKind,
};
use diskdb::scan::{self, cursor_after, Position};
use diskdb::storage::engine::{CommandEngine, EngineContext};
use diskdb::storage::format::{FormatMarker, FORMAT_MARKER_KEY};
use diskdb::storage::rocksdb_storage::{Format2Tuning, RocksDBStorage, StorageOptions};
use diskdb::storage::v2::cid::encode_next_cid;
use diskdb::storage::v2::header::{per_element_record, CountedBody, Header, PerElementBody, ValueType};
use diskdb::storage::v2::keys::{self, KeyClass};
use diskdb::storage::v2::{EngineCounters, DEFAULT_INLINE_MAX_BYTES, DEFAULT_INLINE_MAX_ENTRIES};
use diskdb::storage::Storage;
use diskdb::{Password, Result};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// Seeds of the default run.
const DEFAULT_SEEDS: [u64; 6] = [1, 2, 3, 4, 0xD15C_DB, 20_260_101];
const DEFAULT_STEPS: usize = 3000;
/// A full comparison of every key happens after this many commands.
const AUDIT_EVERY: usize = 250;
/// Both databases are closed and reopened after this many commands.
const REOPEN_EVERY: usize = 1000;
/// How many preceding commands a failure report lists.
const HISTORY: usize = 50;

/// How replies whose element order the command does not define are compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplyOrder {
    /// The elements must be the same; their order is ignored. Valid whatever
    /// order either engine returns.
    Any,
    /// The replies must be identical, order included. Two format-1 databases
    /// fail this: their order is the iteration order of a hash table.
    Exact,
    /// The right-hand engine must return the elements in ascending byte
    /// order, exactly as it replies; the left-hand engine may return them in
    /// any order, and the two are compared as sets. For format 1 on the left
    /// and format 2 on the right: format 2 promises sorted replies, format 1
    /// promises no order.
    SortedOnRight,
}

/// What counts as "the same reply". Everything not named here is always
/// compared exactly, error text included.
#[derive(Clone, Copy, Debug)]
struct Comparison {
    /// Order of the members in a `SMEMBERS` reply.
    set_member_order: ReplyOrder,
    /// Order of the field/value pairs in an `HGETALL` reply.
    hash_field_order: ReplyOrder,
}

impl Comparison {
    const ANY_ORDER: Comparison = Comparison {
        set_member_order: ReplyOrder::Any,
        hash_field_order: ReplyOrder::Any,
    };
    const EXACT_ORDER: Comparison = Comparison {
        set_member_order: ReplyOrder::Exact,
        hash_field_order: ReplyOrder::Exact,
    };

    /// What format 2 promises when it is the right-hand side.
    const SORTED_ON_RIGHT: Comparison = Comparison {
        set_member_order: ReplyOrder::SortedOnRight,
        hash_field_order: ReplyOrder::SortedOnRight,
    };

    fn from_env() -> Comparison {
        match std::env::var("DISKDB_DIFF_ORDER").ok().as_deref() {
            None | Some("any") => Comparison::ANY_ORDER,
            Some("exact") => Comparison::EXACT_ORDER,
            Some(other) => panic!("DISKDB_DIFF_ORDER must be 'any' or 'exact', not {:?}", other),
        }
    }
}

/// What the generator may produce beyond the always-on classes.
#[derive(Clone, Copy, Debug)]
struct GeneratorOptions {
    /// `ZADD` with a NaN score. The parsers reject NaN, and so does the
    /// executor when a request is built directly (embedded use), which is
    /// what happens here: the whole command is refused.
    nan_scores: bool,
}

impl Default for GeneratorOptions {
    fn default() -> Self {
        Self { nan_scores: true }
    }
}

#[derive(Clone, Copy, Debug)]
struct RunConfig {
    seed: u64,
    steps: usize,
    comparison: Comparison,
    generator: GeneratorOptions,
    /// Whether a generated `HSCAN`, `SSCAN` or `ZSCAN` is followed to the
    /// end of its walk (see [`Harness::walk`]). The follow-up calls are not
    /// generated commands, so a test that counts the requests an engine
    /// sees switches this off.
    follow_walks: bool,
}

impl RunConfig {
    fn new(seed: u64, steps: usize) -> RunConfig {
        RunConfig {
            seed,
            steps,
            comparison: Comparison::ANY_ORDER,
            generator: GeneratorOptions::default(),
            follow_walks: true,
        }
    }
}

fn env_number(name: &str) -> Option<u64> {
    let text = std::env::var(name).ok()?;
    let text = text.trim();
    let parsed = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse(),
    };
    Some(parsed.unwrap_or_else(|_| panic!("{} must be a number, not {:?}", name, text)))
}

// ---------------------------------------------------------------------------
// Pseudo-random numbers
// ---------------------------------------------------------------------------

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number in `0..n`.
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// A number in `low..=high`.
    fn between(&mut self, low: i64, high: i64) -> i64 {
        low + self.below((high - low + 1) as u64) as i64
    }

    /// True `numerator` times out of `denominator`.
    fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        self.below(denominator) < numerator
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

// ---------------------------------------------------------------------------
// Input pools
// ---------------------------------------------------------------------------

/// The keys commands are aimed at. Few, so that commands keep hitting keys
/// that hold another type. Includes the empty key and keys with a space, a
/// line break, an interior NUL and multi-byte characters, none of which the
/// line protocol could carry.
const KEYS: [&str; 15] =
    ["k0", "k1", "k2", "k3", "k4", "k5", "k6", "", "k sp", "k\r\nlf", "k\0nul", "ключ", "c0", "c1", "c2"];

/// The keys that short-lived collections are mostly made at (see
/// [`Op::Churn`]). They are among [`KEYS`], so every other command reaches
/// them too.
const CHURN_KEYS: [&str; 3] = ["c0", "c1", "c2"];

/// Keys in the reserved namespace. Every command must refuse them.
const RESERVED_KEYS: [&str; 3] = ["\0", "\0reserved", "\0diskdb\0format"];

/// The value types, used to aim commands at keys that probably hold the
/// right type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Str,
    List,
    Set,
    Hash,
    Zset,
    Json,
    Stream,
}

/// The two keys that commands of one type prefer. Some keys are preferred by
/// two types, so they change type often.
fn preferred_keys(kind: Kind) -> [&'static str; 2] {
    match kind {
        Kind::Str => ["k0", ""],
        Kind::List => ["k1", "k sp"],
        Kind::Set => ["k2", "k\r\nlf"],
        Kind::Hash => ["k3", "k\0nul"],
        Kind::Zset => ["k4", "ключ"],
        Kind::Json => ["k5", "k0"],
        Kind::Stream => ["k6", "k1"],
    }
}

const PLAIN_TOKENS: u64 = 25;
/// Members created by bursts are `e0`..`e449`.
const BURST_TOKENS: u64 = 450;

/// Members, fields and values that are awkward on purpose.
const SPECIAL_TOKENS: &[&str] = &[
    "", " ", "  two  spaces ", "a b", "line\r\nbreak", "\n", "\r", "\t", "nul\0mid", "\0lead", "trail\0",
    "é", "日本語", "🙂", "*", "+", "-", "$", ".", "COUNT", "WITHSCORES", "f0", "v", "\"quoted\"", "{}",
];

/// Text that is, or nearly is, an integer: for the counter commands.
const INTEGER_TOKENS: &[&str] = &[
    "0", "1", "-1", "42", "10", "-0", "+5", "05", " 5", "5 ", "1.5", "1e3", "0x10", "+12", "012", "00", "-01", "-", "+",
    "9223372036854775807", "9223372036854775806", "-9223372036854775808", "-9223372036854775807",
    "9223372036854775808",
];

/// Lengths of the long tokens, chosen around the 4096-byte inline threshold
/// of the planned format.
const LONG_SIZES: [usize; 6] = [100, 600, 1500, 3000, 4096, 5000];
const LONG_VARIANTS: [char; 3] = ['a', 'b', 'c'];

fn long_token(size: usize, variant: char) -> String {
    let mut token = format!("L{}{}:", size, variant);
    while token.len() < size {
        token.push(variant);
    }
    token
}

/// Every token [`Generator::token`] can produce.
fn all_tokens() -> Vec<String> {
    let mut tokens: Vec<String> = (0..PLAIN_TOKENS).map(|n| format!("m{}", n)).collect();
    tokens.extend(SPECIAL_TOKENS.iter().map(|token| token.to_string()));
    tokens.extend(INTEGER_TOKENS.iter().map(|token| token.to_string()));
    tokens.extend((0..BURST_TOKENS).map(|n| format!("e{}", n)));
    for size in LONG_SIZES {
        for variant in LONG_VARIANTS {
            tokens.push(long_token(size, variant));
        }
    }
    tokens
}

const SCORES: &[f64] = &[
    0.0, -0.0, 1.0, -1.0, 1.5, -1.5, 0.1, 2.0, 100.0, 1e300, -1e300, f64::INFINITY, f64::NEG_INFINITY,
    f64::MIN_POSITIVE, 5e-324, f64::MAX, f64::MIN, 9_007_199_254_740_993.0, 0.30000000000000004,
];

const JSON_VALID: &[&str] = &[
    "{\"a\":1}", "[1,2,3]", "\"text\"", "null", "true", "0", "-0", "1.0", "1e2", "12345678901234567890",
    "{\"b\":{\"c\":[true,false,null]},\"a\":\"x\"}", "{\"a\":1,\"a\":2}", " {\"sp\" : [ 1 , 2 ] } ",
    "\"\\u00e9\\n\"", "\"line\r\nbreak\"", "[]", "{}", "\"\"", "{\"\":\"\"}", "[[[[[]]]]]", "\"nul\\u0000\"",
];
const JSON_INVALID: &[&str] = &["", "{", "nope", "{\"a\":}", "[1,", "1e400", "{'a':1}", "\"nul\0\"", "1 2"];
const JSON_PATHS: &[&str] = &["$", "$", "$", ".", ".", "$.a", "", "$$", "a", " $"];

/// Cursors that no scan ever replied with, most of them invalid. `1` (after
/// the empty member), `256` (after a NUL), 2^64 and 2^128 (after eight and
/// sixteen NULs) are valid.
const ODD_CURSORS: &[&str] = &[
    "", "00", "01", "-1", "+1", " 0", "0 ", "abc", "1626f62", "0x1", "1e3", "2", "255", "511", "512", "1", "256",
    "18446744073709551615", "18446744073709551616", "340282366920938463463374607431768211456",
    "99999999999999999999999999999999",
];

/// Stream field names, in no particular order. An `XRANGE` reply is
/// compared exactly, so the order in which an entry's fields were written,
/// and a field written twice, must come back the same from both sides.
const STREAM_FIELDS: &[&str] = &["z", "f0", "a", "f1", "m", "f2", "b", "f3", "f", "", "f sp", "Z", "f\r\n", "f\0x", "fé", "5-1", "0"];

// ---------------------------------------------------------------------------
// Command generator
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Op {
    Get, Set, Incr, Decr, IncrBy, DecrBy, Append,
    // The extra operations: see [`EXTRA_WEIGHTS`].
    SetWith, SetNx, StrLen, MGet, MSet,
    HSetMany, HMGet, HLen, DbSize, Slowlog, InfoSection, XRangeEntries,
    /// The commands of key expiry that answer the same in both formats as
    /// long as no key has an expiry time, which none here ever has: format
    /// 1 cannot hold one. The commands that set one are compared with a
    /// model instead, in `tests/expiry_test.rs`.
    GetDel, GetEx, Ttl, Persist,
    /// `KEYS`, and `SCAN` from cursor 0 with a `COUNT` larger than the
    /// number of keys, which is the whole walk in one call: the cursors of
    /// a longer walk are numbers each executor draws for itself, so two
    /// sides cannot be sent the same one. `tests/keyscan_test.rs` compares
    /// walks of many calls with a model, in both formats. `SCAN` with a
    /// cursor nobody issued is an error on both sides.
    Keys, Scan,
    /// The commands added for Redis compatibility. Both formats answer
    /// each of them from what the key holds, so they are compared like the
    /// others.
    GetRange, LIndex, LTrim, HIncrBy, HKeys, HVals, ZIncrBy, ZRevRange, ZRangeByScore, ZCount, ZRank, XRevRange,
    Unlink,
    /// One `HSET` with 130 to 330 fields, which takes a hash across the
    /// thresholds of the per-element encoding in a single command.
    HashBurst,
    LPush, RPush, LPop, RPop, LRange, LLen,
    SAdd, SRem, SMembers, SIsMember, SCard,
    HSet, HGet, HDel, HGetAll, HExists,
    ZAdd, ZRem, ZRange, ZScore, ZCard,
    HScan, SScan, ZScan,
    JsonSet, JsonGet, JsonDel,
    XAdd, XRange, XLen,
    Type, Del, Exists, Ping, Echo, FlushDb, Info, Backup, Auth, Quit, Hello, Select, Client, CommandInfo,
    /// 50 to 300 additions to one collection or appends to one string, to
    /// grow it well past the thresholds of the planned format (128 entries,
    /// 4096 bytes).
    Burst,
    /// Pops or removals until a collection is probably empty.
    Drain,
    /// The short life of one small collection: made from nothing, grown by
    /// a few commands, read, and then emptied, deleted, overwritten or
    /// left. With small inline thresholds each of these crosses into the
    /// per-element encoding and out of it again.
    Churn,
}

/// How often each operation is chosen, relative to the others.
const WEIGHTS: &[(u32, Op)] = &[
    (6, Op::Get), (6, Op::Set), (3, Op::Incr), (2, Op::Decr), (3, Op::IncrBy), (3, Op::DecrBy), (3, Op::Append),
    (6, Op::LPush), (6, Op::RPush), (3, Op::LPop), (3, Op::RPop), (5, Op::LRange), (2, Op::LLen),
    (7, Op::SAdd), (4, Op::SRem), (3, Op::SMembers), (3, Op::SIsMember), (2, Op::SCard),
    (8, Op::HSet), (3, Op::HGet), (4, Op::HDel), (3, Op::HGetAll), (2, Op::HExists),
    (7, Op::ZAdd), (4, Op::ZRem), (5, Op::ZRange), (3, Op::ZScore), (2, Op::ZCard),
    (8, Op::HScan), (8, Op::SScan), (8, Op::ZScan),
    (4, Op::JsonSet), (3, Op::JsonGet), (2, Op::JsonDel),
    (8, Op::XAdd), (5, Op::XRange), (2, Op::XLen),
    (3, Op::Type), (4, Op::Del), (3, Op::Exists),
    (1, Op::Ping), (1, Op::Echo), (1, Op::FlushDb), (1, Op::Info), (1, Op::Backup), (1, Op::Auth),
    (1, Op::Quit), (1, Op::Hello), (1, Op::Select), (1, Op::Client), (1, Op::CommandInfo),
    (3, Op::Burst), (2, Op::Drain), (24, Op::Churn),
];

/// One command in this many is an extra operation.
const EXTRA_EVERY: u64 = 9;

/// The operations added after the others, and how often each is chosen
/// among them. They are chosen, and their arguments made, with a random
/// number generator of their own ([`Generator::extra`]), so that the stream
/// of the operations in [`WEIGHTS`] is for every seed what it was before
/// these existed, with the extra commands in between.
const EXTRA_WEIGHTS: &[(u32, Op)] = &[
    (4, Op::SetWith), (2, Op::SetNx), (2, Op::StrLen), (3, Op::MGet), (3, Op::MSet),
    (6, Op::HSetMany), (4, Op::HMGet), (3, Op::HLen), (2, Op::DbSize), (1, Op::Slowlog), (2, Op::InfoSection),
    (5, Op::XRangeEntries), (1, Op::HashBurst),
    (1, Op::GetDel), (1, Op::GetEx), (2, Op::Ttl), (1, Op::Persist),
    (2, Op::Keys), (3, Op::Scan),
    (2, Op::GetRange), (3, Op::LIndex), (3, Op::LTrim), (4, Op::HIncrBy), (2, Op::HKeys), (2, Op::HVals),
    (4, Op::ZIncrBy), (3, Op::ZRevRange), (6, Op::ZRangeByScore), (3, Op::ZCount), (3, Op::ZRank), (4, Op::XRevRange),
    (2, Op::Unlink),
];

/// Choose one operation by its weight.
fn pick_weighted(rng: &mut Rng, weights: &[(u32, Op)]) -> Op {
    let total: u32 = weights.iter().map(|(weight, _)| weight).sum();
    let mut ticket = rng.below(total as u64) as u32;
    weights
        .iter()
        .find(|(weight, _)| {
            if ticket < *weight {
                true
            } else {
                ticket -= weight;
                false
            }
        })
        .map(|(_, op)| *op)
        .expect("the ticket is below the total weight")
}

/// One generated command and the time the clock shows when it runs.
#[derive(Clone, Debug)]
struct Step {
    now_ms: u64,
    request: Request,
}

/// A command waiting in the generator's queue.
enum Queued {
    Ready(Request),
    /// An `XADD` whose ID is chosen when its turn comes, from the time the
    /// clock shows then. The ID of a command queued long before it runs
    /// would nearly always be behind the stream's last ID.
    XAddNow { key: String },
    /// [`Generator::sequence_overflow`], likewise decided when its turn comes.
    SequenceOverflowNow { key: String },
}

struct Generator {
    rng: Rng,
    /// The generator of the extra operations ([`EXTRA_WEIGHTS`]). While
    /// one of them is being made and emitted it is swapped with `rng`.
    extra: Rng,
    /// The commands in the queue are those of an extra operation.
    in_extra: bool,
    options: GeneratorOptions,
    now_ms: u64,
    /// Commands already decided: a burst or a drain is many commands.
    queue: VecDeque<Queued>,
    /// Stream IDs used lately, reused as `XRANGE` bounds.
    recent_ids: Vec<String>,
}

impl Generator {
    fn new(seed: u64, options: GeneratorOptions) -> Generator {
        let mut rng = Rng(seed);
        let now_ms = 1_700_000_000_000 + rng.below(1_000_000);
        Generator {
            rng,
            extra: Rng(seed ^ 0x5EED_0F7E_E872_A0B5),
            in_extra: false,
            options,
            now_ms,
            queue: VecDeque::new(),
            recent_ids: Vec::new(),
        }
    }

    fn next_step(&mut self) -> Step {
        if self.queue.is_empty() {
            self.in_extra = self.extra.chance(1, EXTRA_EVERY);
            if self.in_extra {
                std::mem::swap(&mut self.rng, &mut self.extra);
                let op = pick_weighted(&mut self.rng, EXTRA_WEIGHTS);
                self.produce(op);
                std::mem::swap(&mut self.rng, &mut self.extra);
                self.in_extra = !self.queue.is_empty();
            }
        }
        if self.in_extra {
            // The clock's step for this command is the extra generator's too.
            std::mem::swap(&mut self.rng, &mut self.extra);
            let step = self.emit();
            std::mem::swap(&mut self.rng, &mut self.extra);
            return step;
        }
        while self.queue.is_empty() {
            let op = pick_weighted(&mut self.rng, WEIGHTS);
            self.produce(op);
        }
        self.emit()
    }

    /// Move the clock and take the next command from the queue.
    fn emit(&mut self) -> Step {
        // The clock mostly stands still or creeps forward, sometimes jumps,
        // and sometimes goes backwards.
        match self.rng.below(100) {
            0..=54 => {}
            55..=89 => self.now_ms += 1 + self.rng.below(5),
            90..=94 => self.now_ms += 1000 + self.rng.below(100_000),
            _ => self.now_ms -= 1 + self.rng.below(50),
        }
        let request = loop {
            match self.queue.pop_front().expect("the queue was just filled") {
                Queued::Ready(request) => break request,
                Queued::XAddNow { key } => break Request::XAdd { key, id: self.stream_id(), fields: self.stream_fields() },
                Queued::SequenceOverflowNow { key } => {
                    for request in self.sequence_overflow(key).into_iter().rev() {
                        self.queue.push_front(Queued::Ready(request));
                    }
                }
            }
        };
        Step { now_ms: self.now_ms, request }
    }

    fn enqueue(&mut self, request: Request) {
        self.queue.push_back(Queued::Ready(request));
    }

    // Inputs

    /// A glob pattern for `KEYS` and `SCAN`: some match many of [`KEYS`],
    /// some one, some none, and one names a reserved key.
    fn key_pattern(&mut self) -> String {
        self.rng
            .pick(&[
                "*", "k*", "k?", "k[0-3]", "k[^0-3]", "c*", "*1", "", "k sp", "k *", "k\r\n*", "k\0*", "*\0*", "\0*",
                "ключ", "к*", "*ч", "k\\*", "[kc][0-2]", "nothing*", "k0", "k9", "?", "??", "*?*",
            ])
            .to_string()
    }

    fn key(&mut self, kind: Kind) -> String {
        if self.rng.chance(1, 60) {
            self.rng.pick(&RESERVED_KEYS).to_string()
        } else if self.rng.chance(7, 10) {
            self.rng.pick(&preferred_keys(kind)).to_string()
        } else {
            self.rng.pick(&KEYS).to_string()
        }
    }

    /// Like [`Generator::key`], but rarely a key of another type: for the
    /// commands that replace whatever a key holds, which would otherwise
    /// leave few collections to grow large.
    fn own_key(&mut self, kind: Kind) -> String {
        if self.rng.chance(1, 8) {
            self.key(kind)
        } else {
            self.rng.pick(&preferred_keys(kind)).to_string()
        }
    }

    /// A key that probably holds a value of any one type.
    fn any_key(&mut self) -> String {
        let kind = *self.rng.pick(&[Kind::Str, Kind::List, Kind::Set, Kind::Hash, Kind::Zset, Kind::Json, Kind::Stream]);
        self.key(kind)
    }

    fn keys(&mut self) -> Vec<String> {
        let count = self.rng.between(1, 4);
        let mut keys: Vec<String> = Vec::new();
        for _ in 0..count {
            // Repeats matter: EXISTS counts every occurrence, DEL counts a
            // key once.
            if !keys.is_empty() && self.rng.chance(1, 4) {
                let repeat = self.rng.pick(&keys).clone();
                keys.push(repeat);
            } else if self.rng.chance(1, 40) {
                keys.push(self.rng.pick(&RESERVED_KEYS).to_string());
            } else {
                keys.push(self.rng.pick(&KEYS).to_string());
            }
        }
        keys
    }

    /// A member, field or value.
    fn token(&mut self) -> String {
        match self.rng.below(100) {
            0..=51 => format!("m{}", self.rng.below(PLAIN_TOKENS)),
            52..=75 => self.rng.pick(SPECIAL_TOKENS).to_string(),
            76..=87 => format!("e{}", self.rng.below(BURST_TOKENS)),
            88..=91 => long_token(*self.rng.pick(&LONG_SIZES), *self.rng.pick(&LONG_VARIANTS)),
            _ => self.rng.pick(INTEGER_TOKENS).to_string(),
        }
    }

    /// A value for a string key: often an integer, for the counter commands.
    fn string_value(&mut self) -> String {
        if self.rng.chance(2, 5) {
            self.rng.pick(INTEGER_TOKENS).to_string()
        } else {
            self.token()
        }
    }

    /// One to `max` tokens, sometimes with one of them repeated.
    fn tokens(&mut self, max: i64) -> Vec<String> {
        let count = self.rng.between(1, max);
        let mut tokens: Vec<String> = (0..count).map(|_| self.token()).collect();
        if self.rng.chance(1, 5) {
            let repeat = self.rng.pick(&tokens).clone();
            tokens.push(repeat);
        }
        tokens
    }

    fn delta(&mut self) -> i64 {
        match self.rng.below(10) {
            0..=4 => self.rng.between(-20, 20),
            5..=6 => *self.rng.pick(&[i64::MAX, i64::MIN, i64::MAX - 1, i64::MIN + 1, 0]),
            _ => self.rng.next() as i64,
        }
    }

    /// A range index: small, around a collection's length, or extreme.
    fn index(&mut self) -> i64 {
        match self.rng.below(100) {
            0..=39 => self.rng.between(-6, 6),
            40..=69 => self.rng.between(-450, 450),
            70..=84 => {
                let near = self.rng.between(126, 130);
                if self.rng.chance(1, 2) { near } else { -near }
            }
            _ => *self.rng.pick(&[i64::MIN, i64::MAX, i64::MIN + 1, i64::MAX - 1, -1, 0]),
        }
    }

    /// The count of `LPOP` or `RPOP`: mostly none; otherwise 0, a few,
    /// about as many as an inline list holds, or more than any list has.
    fn pop_count(&mut self) -> Option<usize> {
        match self.rng.below(100) {
            0..=54 => None,
            55..=61 => Some(0),
            62..=81 => Some(self.rng.between(1, 4) as usize),
            82..=93 => Some(self.rng.between(5, 140) as usize),
            _ => Some(*self.rng.pick(&[1000, usize::MAX])),
        }
    }

    fn score(&mut self) -> f64 {
        if self.options.nan_scores && self.rng.chance(1, 40) {
            return if self.rng.chance(1, 2) { f64::NAN } else { -f64::NAN };
        }
        if self.rng.chance(1, 2) {
            // Few distinct values, so ties are common.
            self.rng.between(-3, 12) as f64
        } else {
            *self.rng.pick(SCORES)
        }
    }

    /// One end of a score range: mostly near the few scores that are
    /// common, now and then exclusive, infinite or zero with either sign.
    fn score_bound(&mut self) -> ScoreBound {
        let value = match self.rng.below(10) {
            0..=5 => self.rng.between(-4, 13) as f64,
            6 => f64::NEG_INFINITY,
            7 => f64::INFINITY,
            8 => *self.rng.pick(&[0.0, -0.0, 0.5, 2.5, -1.5, 1e300, -1e300]),
            _ => {
                let score = *self.rng.pick(SCORES);
                if score.is_nan() { 0.0 } else { score }
            }
        };
        ScoreBound { value, exclusive: self.rng.chance(1, 3) }
    }

    /// A score range: mostly with its ends in order, sometimes not.
    fn score_range(&mut self) -> ScoreRange {
        let (a, b) = (self.score_bound(), self.score_bound());
        if a.value > b.value && self.rng.chance(4, 5) {
            ScoreRange { min: b, max: a }
        } else {
            ScoreRange { min: a, max: b }
        }
    }

    /// One call of a cursor command: mostly the start of a walk; otherwise
    /// a cursor after some member that may or may not be there (what a walk
    /// holds after the collection changed, or was replaced, under it), or a
    /// cursor that is none. The count is sometimes out of range.
    fn scan(&mut self, kind: ScanKind) -> Request {
        let key = self.key(kind.key_kind());
        let cursor = match self.rng.below(100) {
            0..=59 => "0".to_string(),
            // The long tokens are longer than a cursor may name.
            60..=84 => cursor_after(self.token().as_bytes()),
            85..=86 => "7".repeat(*self.rng.pick(&[100, 2467, 2468, 30_000])),
            _ => self.rng.pick(ODD_CURSORS).to_string(),
        };
        let count = match self.rng.below(22) {
            0..=6 => None,
            7..=8 => Some(1),
            9 => Some(2),
            10..=11 => Some(3),
            12 => Some(5),
            13 => Some(7),
            14 => Some(10),
            15 => Some(50),
            16 => Some(100),
            17 => Some(129),
            18 => Some(10_000),
            19 => Some(0),
            20 => Some(10_001),
            _ => Some(usize::MAX),
        };
        kind.request(&key, &cursor, count)
    }

    fn stream_fields(&mut self) -> Vec<(String, String)> {
        let count = self.rng.between(1, 6);
        let mut fields: Vec<(String, String)> = Vec::new();
        for _ in 0..count {
            let name = self.rng.pick(STREAM_FIELDS).to_string();
            fields.push((name, self.token()));
        }
        // A repeated field name, with another value or the same one: both
        // pairs are kept, where they were written.
        if self.rng.chance(1, 4) {
            let (name, value) = self.rng.pick(&fields).clone();
            let value = if self.rng.chance(1, 3) { value } else { self.token() };
            let at = self.rng.below(fields.len() as u64 + 1) as usize;
            fields.insert(at, (name, value));
        }
        fields
    }

    /// An ID for `XADD`: `*`, `<ms>-*`, explicit IDs above, at and below the
    /// stream's probable last ID, numerals that are not in canonical form,
    /// and text that is not an ID at all.
    fn stream_id(&mut self) -> String {
        let now = self.now_ms;
        let id = match self.rng.below(100) {
            0..=39 => "*".to_string(),
            40..=51 => format!("{}-{}", now, self.rng.below(5)),
            // Ahead of the clock, so a later `*` continues its sequence.
            52..=59 => format!("{}-{}", now + 1 + self.rng.below(20), self.rng.below(3)),
            // Behind the clock: refused unless the stream is new or far behind.
            60..=64 => format!("{}-{}", now - 1 - self.rng.below(1000), self.rng.below(3)),
            // The sequence number is left to the server.
            65..=73 => match self.rng.below(8) {
                0..=2 => format!("{}-*", now),
                3..=4 => format!("{}-*", now + 1 + self.rng.below(20)),
                5 => format!("{}-*", now - 1 - self.rng.below(1000)),
                6 => self.rng.pick(&["0-*", "5-*", "007-*", "+5-*"]).to_string(),
                _ => "18446744073709551615-*".to_string(),
            },
            74..=77 => self.rng.pick(&["0", "5", "0-0", "0-1", "5-0", "5-1", "00-00", "+0-0", "00"]).to_string(),
            78..=81 => now.to_string(),
            // IDs, but not in canonical `ms-seq` form: accepted, and stored
            // in canonical form.
            82..=86 => match self.rng.below(4) {
                0 => format!("00{}-0{}", now + self.rng.below(20), self.rng.below(3)),
                1 => format!("+{}-+{}", now + self.rng.below(20), self.rng.below(3)),
                2 => format!("0{}", now + 1 + self.rng.below(20)),
                _ => self.rng.pick(&["007-1", "+5-1", "5-01", "5-+1", "+7"]).to_string(),
            },
            // Around and beyond `u64` milliseconds and sequence numbers.
            87..=89 => self
                .rng
                .pick(&[
                    "18446744073709551616-0",
                    "18446744073709551616-7",
                    "5-18446744073709551616",
                    "340282366920938463463374607431768211455-3",
                    "340282366920938463463374607431768211456-0",
                    "18446744073709551616-*",
                ])
                .to_string(),
            90..=92 => String::new(),
            _ => {
                let free_form: &[&str] = &[
                    "abc", "x-1", "1-x", "-", "+", "-5", "1-2-3", " 5-1", "5-1 ", "5- 1", "5--1", "5--0", "1-", "-1", "**",
                    "*-*", "*-1", "1-2-*", "5-**", "(5-1", "0x5-1", "id sp", "id\r\nlf", "i\0d", "é-1", "٥-١", "",
                ];
                self.rng.pick(free_form).to_string()
            }
        };
        self.remember_id(match id.strip_suffix('*') {
            Some(start) => format!("{}0", if start.is_empty() { format!("{}-", now) } else { start.to_string() }),
            None => id.clone(),
        });
        id
    }

    /// The last sequence number of a millisecond, then `*`, which must move
    /// on to the next millisecond, then `<ms>-*` for the full millisecond,
    /// which must be refused.
    fn sequence_overflow(&mut self, key: String) -> Vec<Request> {
        let ms = self.now_ms + 30 + self.rng.below(1000);
        self.remember_id(format!("{}-18446744073709551615", ms));
        [format!("{}-18446744073709551615", ms), "*".to_string(), format!("{}-*", ms), "*".to_string()]
            .into_iter()
            .map(|id| Request::XAdd { key: key.clone(), id, fields: self.stream_fields() })
            .collect()
    }

    /// Fill a stream up to the greatest possible ID, after which nothing can
    /// be added. Mostly the stream is deleted afterwards, so that the key
    /// can be used again.
    fn id_exhaustion(&mut self) {
        let key = self.rng.pick(&preferred_keys(Kind::Stream)).to_string();
        self.id_exhaustion_on(key);
    }

    fn id_exhaustion_on(&mut self, key: String) {
        let ids: &[&str] = match self.rng.below(3) {
            0 => &["18446744073709551615-18446744073709551614", "*", "*", "18446744073709551615-*", "5-5"],
            1 => &["18446744073709551615-18446744073709551615", "*", "0-0", "abc"],
            _ => &["18446744073709551615", "18446744073709551615-*", "*", "*", "*"],
        };
        for id in ids {
            let fields = self.stream_fields();
            self.enqueue(Request::XAdd { key: key.clone(), id: id.to_string(), fields });
        }
        self.enqueue(Request::XRange { key: key.clone(), start: "18446744073709551615".to_string(), end: "+".to_string(), count: None });
        if self.rng.chance(3, 4) {
            self.enqueue(Request::Del { keys: vec![key] });
        }
    }

    fn remember_id(&mut self, id: String) {
        if self.recent_ids.len() < 16 {
            self.recent_ids.push(id);
        } else {
            let slot = self.rng.below(16) as usize;
            self.recent_ids[slot] = id;
        }
    }

    fn stream_bound(&mut self, lower: bool) -> String {
        let now = self.now_ms;
        let open = if lower { "-" } else { "+" };
        match self.rng.below(100) {
            0..=34 => open.to_string(),
            35..=59 if !self.recent_ids.is_empty() => self.rng.pick(&self.recent_ids).clone(),
            35..=59 => open.to_string(),
            // Without a sequence number: the whole millisecond.
            60..=69 => (now as i64 + self.rng.between(-30, 30)).to_string(),
            70..=79 => format!("{}-{}", now as i64 + self.rng.between(-30, 30), self.rng.below(3)),
            80..=85 => self
                .rng
                .pick(&[
                    "0",
                    "0-0",
                    "5",
                    "007",
                    "+5-01",
                    "5-18446744073709551615",
                    "18446744073709551615",
                    "18446744073709551615-18446744073709551615",
                ])
                .to_string(),
            // The open bound of the other end.
            86..=90 => if lower { "+" } else { "-" }.to_string(),
            _ => self
                .rng
                .pick(&[
                    "abc", "", "1-", "-1", "1-2-3", " ", "5-x", "5-*", "*", "(5-1", " 5", "5-18446744073709551616",
                    "18446744073709551616", "340282366920938463463374607431768211456",
                ])
                .to_string(),
        }
    }

    // Commands

    fn produce(&mut self, op: Op) {
        let request = match op {
            Op::Get => Request::Get { key: self.key(Kind::Str) },
            Op::Set => Request::Set { key: self.key(Kind::Str), value: self.string_value() },
            Op::Incr => Request::Incr { key: self.key(Kind::Str) },
            Op::Decr => Request::Decr { key: self.key(Kind::Str) },
            Op::IncrBy => Request::IncrBy { key: self.key(Kind::Str), delta: self.delta() },
            Op::DecrBy => Request::DecrBy { key: self.key(Kind::Str), delta: self.delta() },
            Op::Append => Request::Append { key: self.key(Kind::Str), value: self.string_value() },
            Op::SetWith => Request::SetWith {
                key: self.own_key(Kind::Str),
                value: self.string_value(),
                condition: *self.rng.pick(&[None, Some(SetCondition::IfAbsent), Some(SetCondition::IfExists)]),
                get: self.rng.chance(1, 2),
                // `KEEPTTL` keeps what no key has.
                expiry: if self.rng.chance(1, 4) { SetExpiry::Keep } else { SetExpiry::Clear },
            },
            Op::GetDel => Request::GetDel { key: self.own_key(Kind::Str) },
            Op::GetEx => Request::GetEx {
                key: self.own_key(Kind::Str),
                expiry: if self.rng.chance(1, 2) { Some(GetExpiry::Persist) } else { None },
            },
            Op::Ttl => Request::Ttl {
                key: self.any_key(),
                kind: *self.rng.pick(&[TtlKind::Ttl, TtlKind::PTtl, TtlKind::ExpireTime, TtlKind::PExpireTime]),
            },
            Op::Persist => Request::Persist { key: self.any_key() },
            Op::SetNx => Request::SetNx { key: self.own_key(Kind::Str), value: self.string_value() },
            Op::StrLen => Request::StrLen { key: self.key(Kind::Str) },
            Op::MGet => Request::MGet { keys: self.keys() },
            // Mostly string keys, now and then a key twice. One time in
            // five keys of any type: `MSET` replaces whatever is there, a
            // per-element collection too.
            Op::MSet => {
                let keys = if self.rng.chance(1, 5) {
                    self.keys()
                } else {
                    let mut keys: Vec<String> = (0..self.rng.between(1, 3)).map(|_| self.own_key(Kind::Str)).collect();
                    if self.rng.chance(1, 4) {
                        keys.push(keys[0].clone());
                    }
                    keys
                };
                Request::MSet { pairs: keys.into_iter().map(|key| (key, self.string_value())).collect() }
            }

            Op::LPush => Request::LPush { key: self.key(Kind::List), values: self.tokens(5) },
            Op::RPush => Request::RPush { key: self.key(Kind::List), values: self.tokens(5) },
            Op::LPop => Request::LPop { key: self.key(Kind::List), count: self.pop_count() },
            Op::RPop => Request::RPop { key: self.key(Kind::List), count: self.pop_count() },
            Op::LRange => Request::LRange { key: self.key(Kind::List), start: self.index(), stop: self.index() },
            Op::LLen => Request::LLen { key: self.key(Kind::List) },

            Op::SAdd => Request::SAdd { key: self.key(Kind::Set), members: self.tokens(5) },
            Op::SRem => Request::SRem { key: self.key(Kind::Set), members: self.tokens(5) },
            Op::SMembers => Request::SMembers { key: self.key(Kind::Set) },
            Op::SIsMember => Request::SIsMember { key: self.key(Kind::Set), member: self.token() },
            Op::SCard => Request::SCard { key: self.key(Kind::Set) },

            Op::HSet => Request::HSet { key: self.key(Kind::Hash), field: self.token(), value: self.token() },
            // Now and then a field twice: it gets its last value and
            // counts once.
            Op::HSetMany => {
                let fields = self.tokens(6);
                Request::HSetMany {
                    key: self.key(Kind::Hash),
                    pairs: fields.into_iter().map(|field| (field, self.token())).collect(),
                }
            }
            Op::HGet => Request::HGet { key: self.key(Kind::Hash), field: self.token() },
            Op::HMGet => Request::HMGet { key: self.key(Kind::Hash), fields: self.tokens(5) },
            Op::HLen => Request::HLen { key: self.key(Kind::Hash) },
            Op::HashBurst => {
                let key = self.rng.pick(&preferred_keys(Kind::Hash)).to_string();
                // Mostly from nothing, so that the key certainly is a hash.
                if self.rng.chance(7, 10) {
                    self.enqueue(Request::Del { keys: vec![key.clone()] });
                }
                let base = self.rng.below(BURST_TOKENS);
                let pairs = (0..130 + self.rng.below(201))
                    .map(|i| (format!("e{}", (base + i) % BURST_TOKENS), self.token()))
                    .collect();
                Request::HSetMany { key, pairs }
            }
            Op::HDel => Request::HDel { key: self.key(Kind::Hash), fields: self.tokens(5) },
            Op::HGetAll => Request::HGetAll { key: self.key(Kind::Hash) },
            Op::HExists => Request::HExists { key: self.key(Kind::Hash), field: self.token() },

            Op::ZAdd => {
                let key = self.key(Kind::Zset);
                let members = self.tokens(4).into_iter().map(|member| (self.score(), member)).collect();
                Request::ZAdd { key, members }
            }
            Op::ZRem => Request::ZRem { key: self.key(Kind::Zset), members: self.tokens(5) },
            Op::ZRange => Request::ZRange {
                key: self.key(Kind::Zset),
                start: self.index(),
                stop: self.index(),
                with_scores: self.rng.chance(1, 2),
            },
            Op::ZScore => Request::ZScore { key: self.key(Kind::Zset), member: self.token() },
            Op::ZCard => Request::ZCard { key: self.key(Kind::Zset) },

            Op::HScan => self.scan(ScanKind::Hash),
            Op::SScan => self.scan(ScanKind::Set),
            Op::ZScan => self.scan(ScanKind::Zset),

            Op::JsonSet => {
                let value = if self.rng.chance(1, 6) { self.rng.pick(JSON_INVALID) } else { self.rng.pick(JSON_VALID) };
                Request::JsonSet {
                    key: self.key(Kind::Json),
                    path: self.rng.pick(JSON_PATHS).to_string(),
                    value: value.to_string(),
                }
            }
            Op::JsonGet => Request::JsonGet { key: self.key(Kind::Json), path: self.rng.pick(JSON_PATHS).to_string() },
            Op::JsonDel => Request::JsonDel { key: self.key(Kind::Json), path: self.rng.pick(JSON_PATHS).to_string() },

            Op::XAdd => match self.rng.below(100) {
                0..=4 => {
                    let key = self.rng.pick(&preferred_keys(Kind::Stream)).to_string();
                    return self.queue.push_back(Queued::SequenceOverflowNow { key });
                }
                5..=7 => return self.id_exhaustion(),
                _ => Request::XAdd { key: self.key(Kind::Stream), id: self.stream_id(), fields: self.stream_fields() },
            },
            Op::XRange | Op::XRangeEntries => {
                let key = self.key(Kind::Stream);
                let start = self.stream_bound(true);
                let end = self.stream_bound(false);
                let count = match self.rng.below(10) {
                    0..=4 => None,
                    5 => Some(0),
                    6 => Some(1),
                    7 => Some(2),
                    8 => Some(1000),
                    _ => Some(usize::MAX),
                };
                // The flat shape of the line protocol, or the nested one a
                // RESP client gets.
                if matches!(op, Op::XRangeEntries) {
                    Request::XRangeEntries { key, start, end, count }
                } else {
                    Request::XRange { key, start, end, count }
                }
            }
            Op::XLen => Request::XLen { key: self.key(Kind::Stream) },
            Op::XRevRange => {
                let key = self.key(Kind::Stream);
                let start = self.stream_bound(true);
                let end = self.stream_bound(false);
                let count = *self.rng.pick(&[None, None, None, Some(0), Some(1), Some(2), Some(1000), Some(usize::MAX)]);
                if self.rng.chance(1, 2) {
                    Request::XRevRangeEntries { key, end, start, count }
                } else {
                    Request::XRevRange { key, end, start, count }
                }
            }

            Op::GetRange => Request::GetRange { key: self.key(Kind::Str), start: self.index(), end: self.index() },
            Op::LIndex => Request::LIndex { key: self.key(Kind::List), index: self.index() },
            // Mostly a trim that keeps much of the list, so that lists
            // still grow past the thresholds.
            Op::LTrim => {
                let (start, stop) = match self.rng.below(10) {
                    0..=3 => (self.rng.between(0, 3), -1 - self.rng.between(0, 3)),
                    4..=5 => (0, self.rng.between(100, 400)),
                    6 => (-self.rng.between(1, 200), -1),
                    _ => (self.index(), self.index()),
                };
                Request::LTrim { key: self.key(Kind::List), start, stop }
            }
            // A few fields that hold integers, among the fields of the
            // other hash commands, which mostly do not.
            Op::HIncrBy => Request::HIncrBy {
                key: self.key(Kind::Hash),
                field: if self.rng.chance(2, 3) { format!("n{}", self.rng.below(4)) } else { self.token() },
                delta: self.delta(),
            },
            Op::HKeys => Request::HKeys { key: self.key(Kind::Hash) },
            Op::HVals => Request::HVals { key: self.key(Kind::Hash) },
            Op::ZIncrBy => Request::ZIncrBy { key: self.key(Kind::Zset), delta: self.score(), member: self.token() },
            Op::ZRevRange => Request::ZRevRange {
                key: self.key(Kind::Zset),
                start: self.index(),
                stop: self.index(),
                with_scores: self.rng.chance(1, 2),
            },
            Op::ZRangeByScore => Request::ZRangeByScore {
                key: self.key(Kind::Zset),
                range: self.score_range(),
                with_scores: self.rng.chance(1, 2),
                limit: match self.rng.below(10) {
                    0..=4 => None,
                    5..=7 => Some(RangeLimit { offset: self.rng.between(0, 5), count: self.rng.between(-1, 6) }),
                    8 => Some(RangeLimit { offset: self.rng.between(0, 200), count: self.rng.between(1, 200) }),
                    _ => Some(RangeLimit { offset: self.index(), count: self.index() }),
                },
                rev: self.rng.chance(1, 2),
            },
            Op::ZCount => Request::ZCount { key: self.key(Kind::Zset), range: self.score_range() },
            Op::ZRank => Request::ZRank { key: self.key(Kind::Zset), member: self.token() },
            Op::Unlink => Request::Unlink { keys: self.keys() },

            Op::Type => {
                let kind = *self.rng.pick(&[Kind::Str, Kind::List, Kind::Set, Kind::Hash, Kind::Zset, Kind::Json, Kind::Stream]);
                Request::Type { key: self.key(kind) }
            }
            Op::Del => Request::Del { keys: self.keys() },
            Op::Exists => Request::Exists { keys: self.keys() },
            Op::Ping => Request::Ping,
            Op::Echo => Request::Echo { message: self.token() },
            Op::FlushDb => Request::FlushDb,
            Op::Info => Request::Info,
            Op::InfoSection => Request::InfoSection {
                section: self.rng.pick(&["server", "Stats", "commandstats", "storage", "ALL", "nosuch", ""]).to_string(),
            },
            Op::DbSize => Request::DbSize,
            Op::Keys => Request::Keys { pattern: self.key_pattern() },
            Op::Scan => Request::Scan {
                cursor: if self.rng.chance(1, 10) { 1 + self.rng.below(1 << 62) } else { 0 },
                pattern: if self.rng.chance(1, 2) { Some(self.key_pattern()) } else { None },
                count: Some(10_000),
                key_type: if self.rng.chance(1, 2) {
                    Some(*self.rng.pick(&diskdb::keyscan::KeyType::ALL))
                } else {
                    None
                },
            },
            Op::Slowlog => Request::Slowlog {
                action: *self.rng.pick(&[
                    SlowlogAction::Get { count: None },
                    SlowlogAction::Get { count: Some(2) },
                    SlowlogAction::Len,
                    SlowlogAction::Reset,
                ]),
            },
            // Only names that are refused: a successful backup replies with a
            // path, which differs per database. One is made at the end of a run.
            Op::Backup => Request::Backup {
                name: Some(self.rng.pick(&["../escape", "", ".hidden", "a/b", "sp ace", "nul\0"]).to_string()),
            },
            Op::Auth => Request::Auth {
                username: if self.rng.chance(1, 2) { Some("user".to_string()) } else { None },
                password: Password::new(self.token()),
            },
            Op::Quit => Request::Quit,
            Op::Hello => Request::Hello {
                version: *self.rng.pick(&[None, Some(2), Some(3), Some(0), Some(-1)]),
                auth: if self.rng.chance(1, 4) { Some(("user".to_string(), Password::new("secret"))) } else { None },
            },
            Op::Select => Request::Select { db: *self.rng.pick(&[0, 0, 1, -1, i64::MAX]) },
            Op::Client => Request::Client {
                subcommand: self.rng.pick(&["SETNAME", "SETINFO", "GETNAME", "ID", "KILL", "setname", ""]).to_string(),
                args: if self.rng.chance(1, 2) { vec![self.token()] } else { Vec::new() },
            },
            Op::CommandInfo => Request::CommandInfo {
                args: match self.rng.below(4) {
                    0 => Vec::new(),
                    1 => vec!["COUNT".to_string()],
                    2 => vec!["count".to_string()],
                    _ => vec!["DOCS".to_string(), self.token()],
                },
            },
            Op::Burst => return self.burst(),
            Op::Drain => return self.drain(),
            Op::Churn => return self.churn(),
        };
        self.enqueue(request);
    }

    fn burst(&mut self) {
        let kind = *self.rng.pick(&[Kind::List, Kind::Set, Kind::Hash, Kind::Zset, Kind::Stream, Kind::Str]);
        let key = self.rng.pick(&preferred_keys(kind)).to_string();
        // Mostly start from nothing, so the key certainly has the right
        // type. Otherwise the burst may be hundreds of wrong-type errors.
        if self.rng.chance(7, 10) {
            self.enqueue(Request::Del { keys: vec![key.clone()] });
        }
        let count = 50 + self.rng.below(251);
        let base = self.rng.below(150);
        let at_head = self.rng.chance(1, 2);
        // Stream IDs: `*`, explicit and rising, or `<ms>-*` within one
        // millisecond.
        let id_style = *self.rng.pick(&[0, 0, 0, 0, 1, 2]);
        let first_ms = self.now_ms + 1;
        for i in 0..count {
            let key = key.clone();
            let element = format!("e{}", base + i);
            let request = match kind {
                Kind::List => {
                    let mut values = vec![element];
                    if self.rng.chance(1, 4) {
                        values.push(self.token());
                    }
                    if at_head { Request::LPush { key, values } } else { Request::RPush { key, values } }
                }
                Kind::Set => {
                    let mut members = vec![element];
                    if self.rng.chance(1, 4) {
                        members.push(self.token());
                    }
                    Request::SAdd { key, members }
                }
                Kind::Hash => Request::HSet { key, field: element, value: self.token() },
                Kind::Zset => {
                    let score = if self.rng.chance(1, 2) { (i % 17) as f64 } else { self.score() };
                    Request::ZAdd { key, members: vec![(score, element)] }
                }
                Kind::Stream => {
                    if self.rng.chance(1, 80) {
                        self.queue.push_back(Queued::SequenceOverflowNow { key: key.clone() });
                    }
                    // Now and then any ID at all.
                    if self.rng.chance(1, 6) {
                        self.queue.push_back(Queued::XAddNow { key });
                        continue;
                    }
                    let id = match id_style {
                        0 => "*".to_string(),
                        1 => format!("{}-0", first_ms + i),
                        _ => format!("{}-*", first_ms),
                    };
                    Request::XAdd { key, id, fields: self.stream_fields() }
                }
                // A string that grows to many kilobytes.
                Kind::Str => Request::Append { key, value: self.token() },
                Kind::Json => unreachable!("there is no burst of JSON documents"),
            };
            self.enqueue(request);
        }
        if kind == Kind::Stream && id_style != 0 {
            self.remember_id(match id_style {
                1 => format!("{}-0", first_ms + count / 2),
                _ => format!("{}-{}", first_ms, count / 2),
            });
        }
    }

    fn churn(&mut self) {
        let kind = *self.rng.pick(&[Kind::List, Kind::Set, Kind::Hash, Kind::Zset, Kind::Stream]);
        // Mostly one of a few keys of their own, which every type of
        // collection takes turns at; sometimes any key, so that the
        // collection replaces whatever is there, a big one included.
        let key = if self.rng.chance(4, 5) {
            self.rng.pick(&CHURN_KEYS).to_string()
        } else {
            self.rng.pick(&KEYS).to_string()
        };
        // Start from nothing: by DEL, or by SET and DEL so that a string is
        // what gets replaced, or not at all (then the key may hold another
        // type and every command of the cycle is refused).
        match self.rng.below(10) {
            0..=5 => self.enqueue(Request::Del { keys: vec![key.clone()] }),
            6..=7 => {
                let value = self.token();
                self.enqueue(Request::Set { key: key.clone(), value });
                self.enqueue(Request::Del { keys: vec![key.clone()] });
            }
            _ => {}
        }
        // Grow it by a few commands of one to three elements each. The
        // names are the plain tokens, from a random place on. One cycle in
        // four is of long elements instead, of which two or three are more
        // than 4096 bytes together: enough for the per-element encoding
        // with the default thresholds too.
        let first = self.rng.below(PLAIN_TOKENS);
        let long = self.rng.chance(1, 4);
        let mut names: Vec<String> = Vec::new();
        let mut pushed = 0;
        for _ in 0..self.rng.between(1, 5) {
            let mut batch: Vec<String> = Vec::new();
            for _ in 0..self.rng.between(1, 3) {
                let name = if long {
                    let at = first as usize + names.len();
                    long_token(LONG_SIZES[2 + at % 4], LONG_VARIANTS[(at / 4) % 3])
                } else if self.rng.chance(1, 8) {
                    self.token()
                } else {
                    format!("m{}", (first + names.len() as u64) % PLAIN_TOKENS)
                };
                names.push(name.clone());
                batch.push(name);
            }
            pushed += batch.len();
            let key = key.clone();
            match kind {
                Kind::List => {
                    let at_head = self.rng.chance(1, 2);
                    self.enqueue(if at_head { Request::LPush { key, values: batch } } else { Request::RPush { key, values: batch } });
                }
                Kind::Set => self.enqueue(Request::SAdd { key, members: batch }),
                Kind::Hash => {
                    for field in batch {
                        let value = self.token();
                        self.enqueue(Request::HSet { key: key.clone(), field, value });
                    }
                }
                Kind::Zset => {
                    let members = batch.into_iter().map(|member| (self.score(), member)).collect();
                    self.enqueue(Request::ZAdd { key, members });
                }
                Kind::Stream => {
                    for _ in batch {
                        self.queue.push_back(Queued::XAddNow { key: key.clone() });
                    }
                }
                Kind::Str | Kind::Json => unreachable!("only collections are churned"),
            }
        }
        // Look at it.
        let probe = self.rng.pick(&names).clone();
        let read = match kind {
            Kind::List => Request::LRange { key: key.clone(), start: 0, stop: -1 },
            Kind::Set => match self.rng.below(4) {
                0 => Request::SMembers { key: key.clone() },
                1 => Request::SCard { key: key.clone() },
                2 => ScanKind::Set.request(&key, "0", Some(1 + self.rng.below(3) as usize)),
                _ => Request::SIsMember { key: key.clone(), member: probe },
            },
            Kind::Hash => match self.rng.below(4) {
                0 => Request::HGetAll { key: key.clone() },
                1 => Request::HGet { key: key.clone(), field: probe },
                2 => ScanKind::Hash.request(&key, "0", Some(1 + self.rng.below(3) as usize)),
                _ => Request::HExists { key: key.clone(), field: probe },
            },
            Kind::Zset => match self.rng.below(3) {
                0 => ScanKind::Zset.request(&key, "0", Some(1 + self.rng.below(3) as usize)),
                _ => Request::ZRange { key: key.clone(), start: 0, stop: -1, with_scores: true },
            },
            Kind::Stream => Request::XLen { key: key.clone() },
            Kind::Str | Kind::Json => unreachable!("only collections are churned"),
        };
        self.enqueue(read);
        // End it: remove every element it was given (all at once, or one
        // command per element), remove some, delete it, overwrite it with
        // a string, or leave it for other commands to find.
        match self.rng.below(10) {
            0..=3 => {
                let one_by_one = self.rng.chance(1, 2);
                let chunks: Vec<Vec<String>> = match (kind, one_by_one) {
                    (Kind::List, _) => (0..pushed).map(|_| Vec::new()).collect(),
                    (_, true) => names.iter().map(|name| vec![name.clone()]).collect(),
                    (_, false) => vec![names.clone()],
                };
                for (index, chunk) in chunks.into_iter().enumerate() {
                    let key = key.clone();
                    self.enqueue(match kind {
                        Kind::List if index % 2 == 0 => Request::LPop { key, count: None },
                        Kind::List => Request::RPop { key, count: None },
                        Kind::Set => Request::SRem { key, members: chunk },
                        Kind::Hash => Request::HDel { key, fields: chunk },
                        Kind::Zset => Request::ZRem { key, members: chunk },
                        // Nothing removes one stream entry.
                        Kind::Stream => Request::Del { keys: vec![key] },
                        Kind::Str | Kind::Json => unreachable!("only collections are churned"),
                    });
                    if kind == Kind::Stream {
                        break;
                    }
                }
                // Half the time start the next one at once: it is inline
                // again, whatever the one before it was.
                if self.rng.chance(1, 2) {
                    let key = key.clone();
                    let name = self.token();
                    self.enqueue(match kind {
                        Kind::List => Request::RPush { key, values: vec![name] },
                        Kind::Set => Request::SAdd { key, members: vec![name] },
                        Kind::Hash => Request::HSet { key, field: name, value: "again".to_string() },
                        Kind::Zset => Request::ZAdd { key, members: vec![(1.0, name)] },
                        Kind::Stream => Request::XLen { key },
                        Kind::Str | Kind::Json => unreachable!("only collections are churned"),
                    });
                }
            }
            4 => {
                let some: Vec<String> = names.iter().take(names.len().div_ceil(2)).cloned().collect();
                let key = key.clone();
                self.enqueue(match kind {
                    Kind::List => Request::LPop { key, count: None },
                    Kind::Set => Request::SRem { key, members: some },
                    Kind::Hash => Request::HDel { key, fields: some },
                    Kind::Zset => Request::ZRem { key, members: some },
                    Kind::Stream => Request::XLen { key },
                    Kind::Str | Kind::Json => unreachable!("only collections are churned"),
                });
            }
            5..=6 => self.enqueue(Request::Del { keys: vec![key] }),
            7 => {
                let value = self.string_value();
                self.enqueue(Request::Set { key, value });
            }
            // A stream that is certainly a stream: run it out of IDs.
            8 if kind == Kind::Stream => self.id_exhaustion_on(key),
            _ => {}
        }
    }

    fn drain(&mut self) {
        let kind = *self.rng.pick(&[Kind::List, Kind::Set, Kind::Hash, Kind::Zset, Kind::Stream]);
        let key = self.rng.pick(&preferred_keys(kind)).to_string();
        match kind {
            Kind::List => {
                let count = 20 + self.rng.below(331);
                let style = self.rng.below(3);
                for i in 0..count {
                    let key = key.clone();
                    let from_head = match style {
                        0 => true,
                        1 => false,
                        _ => i % 2 == 0,
                    };
                    self.enqueue(if from_head { Request::LPop { key, count: None } } else { Request::RPop { key, count: None } });
                }
            }
            // Nothing removes one stream entry.
            Kind::Stream => self.enqueue(Request::Del { keys: vec![key] }),
            Kind::Set | Kind::Hash | Kind::Zset => {
                let mut names = all_tokens();
                // Half the time remove only part, so the collection shrinks
                // without disappearing.
                if self.rng.chance(1, 2) {
                    let start = self.rng.below(names.len() as u64) as usize;
                    names.rotate_left(start);
                    names.truncate(names.len() / 2);
                }
                for chunk in names.chunks(8) {
                    let key = key.clone();
                    let names = chunk.to_vec();
                    self.enqueue(match kind {
                        Kind::Set => Request::SRem { key, members: names },
                        Kind::Hash => Request::HDel { key, fields: names },
                        _ => Request::ZRem { key, members: names },
                    });
                }
            }
            Kind::Str | Kind::Json => unreachable!("drains are for collections"),
        }
    }
}

/// The command name of a request. The match is exhaustive on purpose: a new
/// request variant does not compile until it is named here, which is the
/// moment to add it to the generator and to [`ALL_COMMANDS`].
fn command_name(request: &Request) -> &'static str {
    match request {
        Request::Get { .. } => "GET",
        Request::Set { .. } | Request::SetWith { .. } => "SET",
        Request::SetNx { .. } => "SETNX",
        Request::GetDel { .. } => "GETDEL",
        Request::GetEx { .. } => "GETEX",
        Request::Ttl { kind, .. } => kind.command(),
        Request::Persist { .. } => "PERSIST",
        // Never generated here: format 1 refuses them.
        Request::SetEx { .. } => "SETEX",
        Request::Expire { .. } => "EXPIRE",
        Request::StrLen { .. } => "STRLEN",
        Request::MGet { .. } => "MGET",
        Request::MSet { .. } => "MSET",
        Request::Incr { .. } => "INCR",
        Request::Decr { .. } => "DECR",
        Request::IncrBy { .. } => "INCRBY",
        Request::DecrBy { .. } => "DECRBY",
        Request::Append { .. } => "APPEND",
        Request::LPush { .. } => "LPUSH",
        Request::RPush { .. } => "RPUSH",
        Request::LPop { .. } => "LPOP",
        Request::RPop { .. } => "RPOP",
        Request::LRange { .. } => "LRANGE",
        Request::LLen { .. } => "LLEN",
        Request::SAdd { .. } => "SADD",
        Request::SRem { .. } => "SREM",
        Request::SMembers { .. } => "SMEMBERS",
        Request::SIsMember { .. } => "SISMEMBER",
        Request::SCard { .. } => "SCARD",
        Request::HSet { .. } | Request::HSetMany { .. } => "HSET",
        Request::HMGet { .. } => "HMGET",
        Request::HLen { .. } => "HLEN",
        Request::HGet { .. } => "HGET",
        Request::HDel { .. } => "HDEL",
        Request::HGetAll { .. } => "HGETALL",
        Request::HExists { .. } => "HEXISTS",
        Request::ZAdd { .. } => "ZADD",
        Request::ZRem { .. } => "ZREM",
        Request::ZRange { .. } => "ZRANGE",
        Request::ZScore { .. } => "ZSCORE",
        Request::ZCard { .. } => "ZCARD",
        Request::HScan { .. } => "HSCAN",
        Request::SScan { .. } => "SSCAN",
        Request::ZScan { .. } => "ZSCAN",
        Request::JsonSet { .. } => "JSON.SET",
        Request::JsonGet { .. } => "JSON.GET",
        Request::JsonDel { .. } => "JSON.DEL",
        Request::XAdd { .. } => "XADD",
        Request::XRange { .. } | Request::XRangeEntries { .. } => "XRANGE",
        Request::XLen { .. } => "XLEN",
        Request::Type { .. } => "TYPE",
        Request::Del { .. } => "DEL",
        Request::Exists { .. } => "EXISTS",
        Request::Ping => "PING",
        Request::Echo { .. } => "ECHO",
        Request::FlushDb => "FLUSHDB",
        Request::Info | Request::InfoSection { .. } => "INFO",
        Request::DbSize => "DBSIZE",
        Request::Slowlog { .. } => "SLOWLOG",
        Request::Backup { .. } => "BACKUP",
        Request::Auth { .. } => "AUTH",
        Request::Quit => "QUIT",
        Request::Hello { .. } => "HELLO",
        Request::Select { .. } => "SELECT",
        Request::Client { .. } => "CLIENT",
        Request::CommandInfo { .. } => "COMMAND",
        Request::Multi => "MULTI",
        Request::Exec => "EXEC",
        Request::Discard => "DISCARD",
        Request::Watch { .. } => "WATCH",
        Request::Unwatch => "UNWATCH",
        Request::Scan { .. } => "SCAN",
        Request::Keys { .. } => "KEYS",
        Request::GetRange { .. } => "GETRANGE",
        Request::LIndex { .. } => "LINDEX",
        Request::LTrim { .. } => "LTRIM",
        Request::HIncrBy { .. } => "HINCRBY",
        Request::HKeys { .. } => "HKEYS",
        Request::HVals { .. } => "HVALS",
        Request::ZIncrBy { .. } => "ZINCRBY",
        Request::ZRevRange { .. } => "ZREVRANGE",
        Request::ZRangeByScore { rev: false, .. } => "ZRANGEBYSCORE",
        Request::ZRangeByScore { rev: true, .. } => "ZREVRANGEBYSCORE",
        Request::ZCount { .. } => "ZCOUNT",
        Request::ZRank { .. } => "ZRANK",
        Request::XRevRange { .. } | Request::XRevRangeEntries { .. } => "XREVRANGE",
        Request::Unlink { .. } => "UNLINK",
    }
}

/// Every command the executor implements.
///
/// Except the commands that give a key an expiry time (`EXPIRE`, `PEXPIRE`,
/// `EXPIREAT`, `PEXPIREAT`, `SETEX`, `PSETEX` and the options of `SET` and
/// `GETEX` that do): a format-1 database refuses them, so there is nothing
/// to compare. `tests/expiry_test.rs` compares them with a model.
///
/// And except `MULTI`, `EXEC`, `DISCARD`, `WATCH` and `UNWATCH`: they belong
/// to a connection, and a format-1 database refuses transactions.
/// `tests/transaction_test.rs` compares a transaction with the same
/// commands run alone.
const ALL_COMMANDS: [&str; 82] = [
    "GETRANGE", "LINDEX", "LTRIM", "HINCRBY", "HKEYS", "HVALS", "ZINCRBY", "ZREVRANGE", "ZRANGEBYSCORE",
    "ZREVRANGEBYSCORE", "ZCOUNT", "ZRANK", "XREVRANGE", "UNLINK",
    "SCAN", "KEYS",
    "GETDEL", "GETEX", "TTL", "PTTL", "EXPIRETIME", "PEXPIRETIME", "PERSIST",
    "SETNX", "STRLEN", "MGET", "MSET", "HMGET", "HLEN", "DBSIZE", "SLOWLOG", "INFO",
    "GET", "SET", "INCR", "DECR", "INCRBY", "DECRBY", "APPEND", "LPUSH", "RPUSH", "LPOP", "RPOP", "LRANGE", "LLEN",
    "SADD", "SREM", "SMEMBERS", "SISMEMBER", "SCARD", "HSET", "HGET", "HDEL", "HGETALL", "HEXISTS", "ZADD", "ZREM",
    "ZRANGE", "ZSCORE", "ZCARD", "HSCAN", "SSCAN", "ZSCAN", "JSON.SET", "JSON.GET", "JSON.DEL", "XADD", "XRANGE", "XLEN", "TYPE", "DEL",
    "EXISTS", "PING", "ECHO", "FLUSHDB", "BACKUP", "AUTH", "QUIT", "HELLO", "SELECT", "CLIENT", "COMMAND",
];

// ---------------------------------------------------------------------------
// Cursor commands
// ---------------------------------------------------------------------------

/// The three collection types that have a cursor command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanKind {
    Hash,
    Set,
    Zset,
}

impl ScanKind {
    const ALL: [ScanKind; 3] = [ScanKind::Hash, ScanKind::Set, ScanKind::Zset];

    fn key_kind(self) -> Kind {
        match self {
            ScanKind::Hash => Kind::Hash,
            ScanKind::Set => Kind::Set,
            ScanKind::Zset => Kind::Zset,
        }
    }

    fn name(self) -> &'static str {
        match self {
            ScanKind::Hash => "hash",
            ScanKind::Set => "set",
            ScanKind::Zset => "zset",
        }
    }

    /// Reply items per element: a set's members come alone, a hash's fields
    /// with their values and a sorted set's members with their scores.
    fn width(self) -> usize {
        match self {
            ScanKind::Set => 1,
            ScanKind::Hash | ScanKind::Zset => 2,
        }
    }

    fn request(self, key: &str, cursor: &str, count: Option<usize>) -> Request {
        let (key, cursor) = (key.to_string(), cursor.to_string());
        match self {
            ScanKind::Hash => Request::HScan { key, cursor, count, pattern: None },
            ScanKind::Set => Request::SScan { key, cursor, count, pattern: None },
            ScanKind::Zset => Request::ZScan { key, cursor, count, pattern: None },
        }
    }

    /// The command that reads the whole collection at once.
    fn full_read(self, key: &str) -> Request {
        let key = key.to_string();
        match self {
            ScanKind::Hash => Request::HGetAll { key },
            ScanKind::Set => Request::SMembers { key },
            ScanKind::Zset => Request::ZRange { key, start: 0, stop: -1, with_scores: true },
        }
    }

    /// The reply of [`ScanKind::full_read`] as a complete walk returns the
    /// same elements: in ascending order of field or member.
    fn in_walk_order(self, full_read: Response) -> Response {
        match self {
            ScanKind::Set => sorted_members(full_read),
            // Fields and members are unique, so sorting the pairs sorts by them.
            ScanKind::Hash | ScanKind::Zset => sorted_pairs(full_read),
        }
    }
}

/// The parts of a cursor command.
fn scan_parts(request: &Request) -> Option<(ScanKind, &str, &str, Option<usize>)> {
    match request {
        Request::HScan { key, cursor, count, .. } => Some((ScanKind::Hash, key, cursor, *count)),
        Request::SScan { key, cursor, count, .. } => Some((ScanKind::Set, key, cursor, *count)),
        Request::ZScan { key, cursor, count, .. } => Some((ScanKind::Zset, key, cursor, *count)),
        _ => None,
    }
}

/// The cursor and the flat elements of a cursor command's reply, which must
/// be `[cursor, [elements...]]` with every item a string. `None` for
/// anything else, an error reply included.
fn scan_reply(reply: &Response) -> Option<(String, Vec<String>)> {
    let Response::Array(parts) = reply else {
        return None;
    };
    match parts.as_slice() {
        [Response::String(Some(cursor)), elements @ Response::Array(_)] => {
            Some((cursor.clone(), string_items(elements.clone()).ok()?))
        }
        _ => None,
    }
}

/// What is wrong with one call of a walk, by the rules of `diskdb::scan`:
/// `elements` came back with the cursor `next` for a call that asked for
/// `count` elements after `after`.
fn page_fault(kind: ScanKind, count: usize, after: Option<&[u8]>, next: &str, elements: &[String]) -> Option<String> {
    if !elements.len().is_multiple_of(kind.width()) {
        return Some(format!("{} items cannot be whole elements", elements.len()));
    }
    let members: Vec<&[u8]> = elements.iter().step_by(kind.width()).map(|member| member.as_bytes()).collect();
    if let (Some(after), Some(first)) = (after, members.first()) {
        if *first <= after {
            return Some(format!("{:?} is not after the cursor's position", String::from_utf8_lossy(first)));
        }
    }
    if let Some(pair) = members.windows(2).find(|pair| pair[0] >= pair[1]) {
        return Some(format!("{:?} is not after {:?}", String::from_utf8_lossy(pair[1]), String::from_utf8_lossy(pair[0])));
    }
    let too_long = |member: &&[u8]| member.len() > scan::MAX_CURSOR_MEMBER_BYTES;
    // Every element from the `count`th up to the one before the last must be
    // one a call cannot end on; otherwise the call went on too far.
    if members.len() > count && !members[count - 1..members.len() - 1].iter().all(too_long) {
        return Some(format!("{} elements for COUNT {}", members.len(), count));
    }
    if next == scan::FINISHED {
        return None;
    }
    let Some(last) = members.last() else {
        return Some("no element, but the walk is not finished".to_string());
    };
    if members.len() < count {
        return Some(format!("only {} elements for COUNT {}, but the walk is not finished", members.len(), count));
    }
    if too_long(last) {
        return Some(format!("the call ends on a member of {} bytes", last.len()));
    }
    if next != cursor_after(last) {
        return Some(format!("the cursor is not the one after {:?}", String::from_utf8_lossy(last)));
    }
    None
}

// ---------------------------------------------------------------------------
// Reply comparison
// ---------------------------------------------------------------------------

/// The form in which two replies are compared.
///
/// Always: a nil bulk string and a null are the same reply on both wire
/// protocols, so `String(None)` becomes `Null`. (An executor `Err` has
/// already become `Response::Error` with its text; see [`Side::run`].)
/// Depending on `comparison`: the order-insensitive forms of `SMEMBERS`
/// and `HGETALL`. An `XRANGE` reply is never changed: the order of the
/// entries and of the fields inside each entry is data.
fn canonical(request: &Request, reply: Response, comparison: &Comparison) -> Response {
    let reply = without_nil_strings(reply);
    match request {
        // What the executor counts about itself: the uptime, the calls and
        // the microseconds of each command and the memory of the process
        // are not the same in two executors. What must agree is which
        // sections an `INFO` has and which lines each section has, apart
        // from the lines of the commands, whose times differ, and those of
        // the storage, which the formats do not share.
        Request::Info | Request::InfoSection { .. } => match reply {
            Response::String(Some(text)) => string_array(info_outline(&text)),
            other => other,
        },
        // A command is slow or not by the clock of the machine.
        Request::Slowlog { action } => match (action, reply) {
            (SlowlogAction::Get { .. }, Response::Array(_)) => Response::Array(Vec::new()),
            (SlowlogAction::Len, Response::Integer(_)) => Response::Integer(0),
            (_, other) => other,
        },
        Request::SMembers { .. } if comparison.set_member_order != ReplyOrder::Exact => sorted_members(reply),
        Request::HGetAll { .. } if comparison.hash_field_order != ReplyOrder::Exact => sorted_pairs(reply),
        _ => reply,
    }
}

/// For [`ReplyOrder::SortedOnRight`]: what is wrong with the order of the
/// right-hand engine's reply, as that engine returned it. `None` if the
/// order is as promised, or if the comparison promises none.
///
/// A reply in sorted order is its own canonical form, so the check is that
/// canonicalising changes nothing. Strings compare by their bytes.
fn unsorted_on_right(request: &Request, reply: &Response, comparison: &Comparison) -> Option<String> {
    let (order, what) = match request {
        Request::SMembers { .. } => (comparison.set_member_order, "the members are not in ascending order"),
        Request::HGetAll { .. } => (comparison.hash_field_order, "the fields are not in ascending order"),
        _ => return None,
    };
    if order != ReplyOrder::SortedOnRight {
        return None;
    }
    let reply = without_nil_strings(reply.clone());
    if canonical(request, reply.clone(), comparison) == reply {
        return None;
    }
    Some(what.to_string())
}

/// For [`ReplyOrder::SortedOnRight`]: a member or field that the right-hand
/// engine returned twice, which a sorted order alone does not rule out.
fn repeated_on_right(request: &Request, reply: &Response, comparison: &Comparison) -> Option<String> {
    let (order, step) = match request {
        Request::SMembers { .. } => (comparison.set_member_order, 1),
        Request::HGetAll { .. } => (comparison.hash_field_order, 2),
        _ => return None,
    };
    if order != ReplyOrder::SortedOnRight {
        return None;
    }
    let items = string_items(reply.clone()).ok()?;
    let names: Vec<&String> = items.iter().step_by(step).collect();
    names.windows(2).find(|pair| pair[0] == pair[1]).map(|pair| format!("{:?} is returned twice", pair[0]))
}

/// The section titles of an `INFO` text and the names of the lines of each
/// section, without the lines of the `Commandstats` and `Storage` sections.
fn info_outline(text: &str) -> Vec<String> {
    let mut outline = Vec::new();
    let mut names_differ = false;
    for line in text.lines() {
        if let Some(title) = line.strip_prefix("# ") {
            names_differ = matches!(title, "Commandstats" | "Storage");
            outline.push(line.to_string());
        } else if !names_differ {
            if let Some((name, _)) = line.split_once(':') {
                outline.push(name.to_string());
            }
        }
    }
    outline
}

fn without_nil_strings(reply: Response) -> Response {
    match reply {
        Response::String(None) => Response::Null,
        Response::Array(items) => Response::Array(items.into_iter().map(without_nil_strings).collect()),
        other => other,
    }
}

/// The items of an array reply made only of strings; anything else is `Err`
/// with the reply untouched.
fn string_items(reply: Response) -> std::result::Result<Vec<String>, Response> {
    match reply {
        Response::Array(items) if items.iter().all(|item| matches!(item, Response::String(Some(_)))) => Ok(items
            .into_iter()
            .map(|item| match item {
                Response::String(Some(text)) => text,
                _ => unreachable!("checked above"),
            })
            .collect()),
        other => Err(other),
    }
}

fn string_array(items: impl IntoIterator<Item = String>) -> Response {
    Response::Array(items.into_iter().map(|item| Response::String(Some(item))).collect())
}

fn sorted_members(reply: Response) -> Response {
    match string_items(reply) {
        Ok(mut members) => {
            members.sort();
            string_array(members)
        }
        Err(reply) => reply,
    }
}

fn sorted_pairs(reply: Response) -> Response {
    match string_items(reply) {
        Ok(items) if items.len().is_multiple_of(2) => {
            let mut pairs: Vec<(String, String)> = Vec::with_capacity(items.len() / 2);
            let mut items = items.into_iter();
            while let (Some(field), Some(value)) = (items.next(), items.next()) {
                pairs.push((field, value));
            }
            pairs.sort();
            string_array(pairs.into_iter().flat_map(|(field, value)| [field, value]))
        }
        Ok(items) => string_array(items),
        Err(reply) => reply,
    }
}

/// `Debug` output, shortened if it is very long.
fn show(value: &dyn fmt::Debug) -> String {
    const LIMIT: usize = 700;
    let text = format!("{:?}", value);
    if text.len() <= LIMIT {
        return text;
    }
    let mut cut = LIMIT;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{} ... ({} characters in all)", &text[..cut], text.len())
}

/// Where two replies part, for replies too long to compare by eye.
fn first_difference(left: &Response, right: &Response) -> Option<String> {
    let (Response::Array(left), Response::Array(right)) = (left, right) else {
        return None;
    };
    let at = left.iter().zip(right.iter()).position(|(l, r)| l != r);
    Some(match at {
        Some(at) => format!(
            "arrays of {} and {} items first differ at item {}: {} against {}",
            left.len(),
            right.len(),
            at,
            show(&left[at]),
            show(&right[at])
        ),
        None => format!("arrays of {} and {} items; the shorter is a prefix of the longer", left.len(), right.len()),
    })
}

// ---------------------------------------------------------------------------
// Engines under test
// ---------------------------------------------------------------------------

/// Opens the database in a directory, creating it if needed, and returns the
/// executor that runs commands on it with the given clock.
type Opener = Arc<dyn Fn(&Path, Arc<ManualClock>) -> CommandExecutor + Send + Sync>;

/// What a look inside an open database found: the report of the engine's
/// own consistency checker and its counters.
#[derive(Clone, Debug, Default)]
struct Inspection {
    /// Everything the consistency checker found wrong. Must be empty.
    problems: Vec<String>,
    /// Every per-element collection: its key and its collection ID.
    collections: Vec<(Vec<u8>, u64)>,
    /// Number of element records.
    elements: u64,
    /// What the engine did to per-element collections since it was opened.
    counters: EngineCounters,
}

/// Inspects the database that the same spec's `open` opened last.
type Verifier = Arc<dyn Fn() -> Inspection + Send + Sync>;

/// One of the two things being compared.
#[derive(Clone)]
struct EngineSpec {
    label: &'static str,
    open: Opener,
    /// The engine's own check of what it stored, run after every audit and
    /// every reopen. `None` for an engine that has nothing of the kind.
    verify: Option<Verifier>,
}

fn storage_options() -> StorageOptions {
    StorageOptions {
        block_cache_bytes: 8 * 1024 * 1024,
        background_threads: 2,
        // Nothing here survives a crash, and the databases are closed
        // cleanly, so nothing needs syncing.
        sync_mode: SyncMode::No,
        ..StorageOptions::default()
    }
}

fn open_format1_storage(path: &Path) -> Arc<RocksDBStorage> {
    // Format 1 is asked for by name: a new database is format 2 by default.
    let options = StorageOptions { new_database_format: 1, ..storage_options() };
    let storage = RocksDBStorage::with_options(path, &options)
        .unwrap_or_else(|e| panic!("cannot open {}: {}", path.display(), e));
    assert_eq!(storage.format(), FormatMarker { format_version: 1, min_reader_version: 1 });
    assert!(storage.command_engine().is_none(), "a format-1 database runs on the executor's built-in code");
    Arc::new(storage)
}

/// Storage format 1, run by the executor's built-in code.
fn format1() -> EngineSpec {
    EngineSpec {
        label: "format 1",
        open: Arc::new(|path, clock| CommandExecutor::with_clock(open_format1_storage(path), clock)),
        verify: None,
    }
}

/// The sizes above which format 2 stores a set or hash per element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Thresholds {
    entries: usize,
    bytes: usize,
}

impl Thresholds {
    /// What a database gets when nothing is configured.
    const DEFAULT: Thresholds = Thresholds { entries: DEFAULT_INLINE_MAX_ENTRIES, bytes: DEFAULT_INLINE_MAX_BYTES };
    /// Small enough that almost every collection the generator builds
    /// crosses them, again and again.
    const SMALL: Thresholds = Thresholds { entries: 4, bytes: 64 };
}

fn open_format2_storage_with(path: &Path, thresholds: Thresholds) -> Arc<RocksDBStorage> {
    open_format2_storage_tuned(path, thresholds, Format2Tuning::default())
}

fn open_format2_storage_tuned(path: &Path, thresholds: Thresholds, tuning: Format2Tuning) -> Arc<RocksDBStorage> {
    let options = StorageOptions {
        new_database_format: 2,
        inline_max_entries: thresholds.entries,
        inline_max_bytes: thresholds.bytes,
        format2: tuning,
        ..storage_options()
    };
    let storage = RocksDBStorage::with_options(path, &options)
        .unwrap_or_else(|e| panic!("cannot open {}: {}", path.display(), e));
    assert_eq!(storage.format(), FormatMarker { format_version: 2, min_reader_version: 2 });
    assert!(storage.command_engine().is_some(), "a format-2 database runs commands on its own engine");
    assert_eq!(storage.format2_tuning(), Some(tuning));
    Arc::new(storage)
}

fn open_format2_storage(path: &Path) -> Arc<RocksDBStorage> {
    open_format2_storage_with(path, Thresholds::DEFAULT)
}

/// Run format 2's consistency checker on an open database and read its
/// counters.
fn inspect_format2(storage: &RocksDBStorage) -> Inspection {
    let report = storage
        .check()
        .unwrap_or_else(|e| panic!("the consistency checker could not read the database: {}", e))
        .expect("a format-2 database has a consistency checker");
    Inspection {
        problems: report.problems,
        collections: report.collections.iter().map(|collection| (collection.key.clone(), collection.body.cid())).collect(),
        elements: report.elements,
        counters: storage.format2_counters().expect("a format-2 database has counters"),
    }
}

/// Storage format 2 with the given thresholds, run by its own command
/// engine and checked by its own consistency checker. `prepare` runs on the
/// database directory before each open, with the number of opens so far.
fn format2_spec(
    label: &'static str,
    thresholds: Thresholds,
    prepare: Arc<dyn Fn(&Path, usize) + Send + Sync>,
) -> EngineSpec {
    // The database the spec opened last. Weak, so that it closes when its
    // executor is dropped.
    let last_opened: Arc<Mutex<Weak<RocksDBStorage>>> = Arc::new(Mutex::new(Weak::new()));
    let opened = last_opened.clone();
    let opens = Arc::new(AtomicUsize::new(0));
    EngineSpec {
        label,
        open: Arc::new(move |path, clock| {
            prepare(path, opens.fetch_add(1, Ordering::SeqCst));
            let storage = open_format2_storage_with(path, thresholds);
            *opened.lock().unwrap() = Arc::downgrade(&storage);
            CommandExecutor::with_clock(storage, clock)
        }),
        verify: Some(Arc::new(move || {
            let storage = last_opened.lock().unwrap().upgrade().expect("the database is open");
            inspect_format2(&storage)
        })),
    }
}

/// Storage format 2 with the given thresholds and index and read settings:
/// the database's `n`th open uses `tunings[n % tunings.len()]`, so a list
/// of several changes the settings at every reopen, over the files and the
/// log that the settings before left.
fn format2_tuned_spec(label: &'static str, thresholds: Thresholds, tunings: Vec<Format2Tuning>) -> EngineSpec {
    assert!(!tunings.is_empty());
    let last_opened: Arc<Mutex<Weak<RocksDBStorage>>> = Arc::new(Mutex::new(Weak::new()));
    let opened = last_opened.clone();
    let opens = Arc::new(AtomicUsize::new(0));
    EngineSpec {
        label,
        open: Arc::new(move |path, clock| {
            let tuning = tunings[opens.fetch_add(1, Ordering::SeqCst) % tunings.len()];
            let storage = open_format2_storage_tuned(path, thresholds, tuning);
            *opened.lock().unwrap() = Arc::downgrade(&storage);
            CommandExecutor::with_clock(storage, clock)
        }),
        verify: Some(Arc::new(move || {
            let storage = last_opened.lock().unwrap().upgrade().expect("the database is open");
            inspect_format2(&storage)
        })),
    }
}

/// The settings format 2 is compared under, besides its defaults: none at
/// all; each setting switched the other way from the defaults, one at a
/// time; and a rotation through different sets, one per open.
fn tuning_variants() -> Vec<(&'static str, Vec<Format2Tuning>)> {
    let default = Format2Tuning::default();
    let none = Format2Tuning::NONE;
    let flipped = |flip: fn(&mut Format2Tuning)| {
        let mut tuning = default;
        flip(&mut tuning);
        vec![tuning]
    };
    vec![
        ("no settings", vec![none]),
        ("prefix extractor switched", flipped(|t| t.prefix_extractor = !t.prefix_extractor)),
        ("prefix seek switched", flipped(|t| t.prefix_seek = !t.prefix_seek)),
        ("memtable prefix bloom switched", flipped(|t| t.memtable_prefix_bloom = !t.memtable_prefix_bloom)),
        ("memtable whole-key filter switched", flipped(|t| t.memtable_whole_key_filter = !t.memtable_whole_key_filter)),
        ("data-block hash index switched", flipped(|t| t.data_block_hash_index = !t.data_block_hash_index)),
        ("blind SET switched", flipped(|t| t.blind_set = !t.blind_set)),
        ("no flush after removed collections", flipped(|t| t.teardown_flush_limit = 0)),
        ("a flush after every removed collection", flipped(|t| t.teardown_flush_limit = 1)),
        ("no compaction of churned collections", flipped(|t| t.churn_compaction_limit = 0)),
        (
            "a compaction after every scan that steps over a removed record, one after the other",
            flipped(|t| {
                t.churn_compaction_limit = 1;
                t.churn_compaction_rest = 0;
            }),
        ),
        (
            "everything on",
            vec![Format2Tuning {
                prefix_extractor: true,
                prefix_seek: true,
                memtable_prefix_bloom: true,
                memtable_whole_key_filter: true,
                data_block_hash_index: true,
                blind_set: true,
                teardown_flush_limit: 3,
                churn_compaction_limit: 3,
                churn_compaction_rest: 1,
            }],
        ),
        (
            "settings that change at every reopen",
            vec![
                default,
                none,
                Format2Tuning { prefix_extractor: true, prefix_seek: true, memtable_prefix_bloom: true, ..none },
                Format2Tuning { data_block_hash_index: true, blind_set: true, memtable_whole_key_filter: true, ..none },
                Format2Tuning { prefix_extractor: true, ..none },
            ],
        ),
    ]
}

/// Storage format 2 with the default thresholds.
fn format2() -> EngineSpec {
    format2_spec("format 2", Thresholds::DEFAULT, Arc::new(|_, _| {}))
}

/// Storage format 2 with thresholds of 4 entries and 64 bytes.
fn format2_small() -> EngineSpec {
    format2_spec("format 2 with small thresholds", Thresholds::SMALL, Arc::new(|_, _| {}))
}

struct Side {
    spec: EngineSpec,
    // Declared before `_dir` so the database closes before its directory goes.
    executor: Option<CommandExecutor>,
    path: PathBuf,
    _dir: TempDir,
    /// What the verifier has seen: the engine's counters at the last look
    /// since the database was opened, and every collection ID with the key
    /// it belonged to.
    counters_since_open: EngineCounters,
    owners: BTreeMap<u64, Vec<u8>>,
    /// The per-element collections at the last look.
    last_collections: BTreeMap<Vec<u8>, u64>,
}

impl Side {
    fn open(spec: &EngineSpec, clock: &Arc<ManualClock>) -> Side {
        let dir = TempDir::new().expect("cannot create a temporary directory");
        let path = dir.path().join("db");
        let executor = (spec.open)(&path, clock.clone());
        Side {
            spec: spec.clone(),
            executor: Some(executor),
            path,
            _dir: dir,
            counters_since_open: EngineCounters::default(),
            owners: BTreeMap::new(),
            last_collections: BTreeMap::new(),
        }
    }

    /// Close the database and open it again.
    fn reopen(&mut self, clock: &Arc<ManualClock>) {
        self.executor = None;
        self.executor = Some((self.spec.open)(&self.path, clock.clone()));
        self.counters_since_open = EngineCounters::default();
    }

    /// Run the engine's own check, if it has one. Returns what is wrong:
    /// everything its consistency checker reports, and any collection ID
    /// that was used twice. Collection IDs are handed out in ascending
    /// order and never again, across reopens too, so one that is new to
    /// this side must be above every one seen before, and one seen before
    /// must still belong to the same key.
    fn verify(&mut self, stats: &mut Stats) -> Vec<String> {
        let Some(verify) = &self.spec.verify else {
            return Vec::new();
        };
        let inspection = verify();
        let mut problems = inspection.problems;
        let highest_before = self.owners.keys().next_back().copied();
        let mut now = BTreeMap::new();
        for (key, cid) in inspection.collections {
            match self.owners.get(&cid) {
                Some(owner) if *owner != key => problems.push(format!(
                    "collection ID {} belonged to key {:?} and now belongs to key {:?}",
                    cid,
                    String::from_utf8_lossy(owner),
                    String::from_utf8_lossy(&key)
                )),
                Some(_) => {}
                None => {
                    if highest_before.is_some_and(|highest| cid < highest) {
                        problems.push(format!(
                            "collection ID {} is new but is below {}, which was handed out before it",
                            cid,
                            highest_before.unwrap_or_default()
                        ));
                    }
                    // The key had a per-element collection before, lost it
                    // and has a new one.
                    if self.owners.values().any(|owner| *owner == key) {
                        stats.recreated += 1;
                    }
                    self.owners.insert(cid, key.clone());
                }
            }
            now.insert(key, cid);
        }
        stats.checks += 1;
        stats.most_collections = stats.most_collections.max(now.len());
        stats.most_elements = stats.most_elements.max(inspection.elements);
        self.last_collections = now;
        self.counters_since_open = inspection.counters;
        problems
    }

    /// Add the engine's counters since the database was opened to `stats`.
    /// Call it right after [`Side::verify`], before the database is closed.
    fn collect_counters(&mut self, stats: &mut Stats) {
        let counters = std::mem::take(&mut self.counters_since_open);
        stats.conversions += counters.conversions;
        stats.emptied += counters.emptied;
        stats.teardowns += counters.teardowns;
        stats.churn_requests += counters.churn_requests;
        stats.churn_compactions += counters.churn_compactions;
    }

    /// Run one request. An `Err` becomes the error reply a client would see.
    async fn run(&self, request: Request) -> Response {
        let executor = self.executor.as_ref().expect("the database is open");
        match executor.execute(request).await {
            Ok(reply) => reply,
            Err(e) => Response::Error(e.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

/// What the generator and the engines did in a run, for checking that the
/// test still tests what it is meant to.
#[derive(Debug, Default)]
struct Stats {
    /// Generated commands by name. Audit commands are not counted.
    commands: BTreeMap<&'static str, usize>,
    error_replies: usize,
    wrong_type_replies: usize,
    reserved_key_replies: usize,
    overflow_replies: usize,
    nil_replies: usize,
    /// `XADD` replies by outcome.
    stream_ids_given: usize,
    /// `XADD` with an ID that was not written `<ms>-<seq>` (leading zeros, a
    /// `+`, no sequence number) and was accepted.
    stream_ids_made_canonical: usize,
    /// `XADD key <ms>-*` that was accepted.
    stream_sequences_given: usize,
    stream_ids_too_small: usize,
    stream_ids_invalid: usize,
    stream_ids_zero: usize,
    stream_ids_exhausted: usize,
    /// `XADD key *` right after the last sequence number of a millisecond,
    /// answered with the next millisecond.
    stream_sequence_rollovers: usize,
    /// The last ID each key's stream was given.
    last_stream_ids: BTreeMap<String, String>,
    /// `ZADD` refused because of a NaN score.
    nan_scores_refused: usize,
    /// `DEL` naming a key more than once that deleted something.
    deletes_with_repeated_keys: usize,
    /// The largest collection of each type that an audit saw.
    largest: BTreeMap<&'static str, usize>,
    audits: usize,
    reopens: usize,
    /// Runs of an engine's own consistency checker.
    checks: usize,
    /// What the checked engine did to per-element collections: stored a
    /// collection per element, deleted one whose last element was removed,
    /// removed one whole.
    conversions: u64,
    emptied: u64,
    teardowns: u64,
    /// Compactions of one collection's key range that scans or removals
    /// asked for, and those that had finished when the checker last ran
    /// before a close.
    churn_requests: u64,
    churn_compactions: u64,
    /// Keys seen with a per-element collection, then without, then with a
    /// new one.
    recreated: usize,
    /// The most per-element collections and element records a check saw.
    most_collections: usize,
    most_elements: u64,
    /// Calls of cursor commands that the harness made or followed: the
    /// generated ones, the calls that continued them, and the audits'.
    scan_calls: usize,
    /// Walks from cursor 0 to cursor 0 over a collection of the command's
    /// type, each compared with the collection read at once.
    scan_walks: usize,
    /// Those of more than one call.
    scan_multi_call_walks: usize,
    /// The most calls one walk took.
    scan_longest_walk: usize,
    /// By type: walks of more than one call that returned more than 128
    /// elements, which format 2 stores per element at any threshold a run
    /// uses.
    scan_large_walks: BTreeMap<&'static str, usize>,
    /// Generated calls with a cursor other than 0 that returned elements.
    scan_resumed: usize,
    /// Calls that returned more than `COUNT` elements, because they could
    /// not end on a member too long for a cursor.
    scan_extended_calls: usize,
    scan_invalid_cursors: usize,
    scan_invalid_counts: usize,
}

impl Stats {
    fn record_command(&mut self, request: &Request, reply: &Response) {
        *self.commands.entry(command_name(request)).or_default() += 1;
        match reply {
            Response::Error(message) => {
                self.error_replies += 1;
                if message.starts_with("WRONGTYPE") {
                    self.wrong_type_replies += 1;
                } else if message.starts_with("Invalid key") {
                    self.reserved_key_replies += 1;
                } else if message.contains("overflow") {
                    self.overflow_replies += 1;
                } else if message.contains("equal or smaller than the target stream top item") {
                    self.stream_ids_too_small += 1;
                } else if message.contains("Invalid stream ID") {
                    self.stream_ids_invalid += 1;
                } else if message.contains("must be greater than 0-0") {
                    self.stream_ids_zero += 1;
                } else if message.contains("exhausted the last possible ID") {
                    self.stream_ids_exhausted += 1;
                } else if message.contains("not a valid float") {
                    self.nan_scores_refused += 1;
                } else if message.contains(scan::INVALID_CURSOR) {
                    self.scan_invalid_cursors += 1;
                } else if message.contains(scan::INVALID_COUNT) {
                    self.scan_invalid_counts += 1;
                }
            }
            Response::Null => self.nil_replies += 1,
            _ => {}
        }
        match (request, reply) {
            (Request::XAdd { key, id, .. }, Response::String(Some(given))) => {
                self.stream_ids_given += 1;
                if id.ends_with("-*") {
                    self.stream_sequences_given += 1;
                } else if id != "*" && id != given {
                    self.stream_ids_made_canonical += 1;
                }
                let rolled_over = id == "*"
                    && self
                        .last_stream_ids
                        .get(key)
                        .and_then(|last| last.strip_suffix("-18446744073709551615"))
                        .and_then(|ms| ms.parse::<u64>().ok())
                        .is_some_and(|ms| ms.checked_add(1).map(|next| format!("{}-0", next)).as_deref() == Some(given));
                if rolled_over {
                    self.stream_sequence_rollovers += 1;
                }
                self.last_stream_ids.insert(key.clone(), given.clone());
            }
            (Request::Del { keys }, Response::Integer(deleted)) => {
                for key in keys {
                    self.last_stream_ids.remove(key);
                }
                let distinct: std::collections::BTreeSet<&String> = keys.iter().collect();
                if distinct.len() < keys.len() && *deleted > 0 {
                    assert!(*deleted as usize <= distinct.len(), "DEL {:?} counted a key twice: {}", keys, deleted);
                    self.deletes_with_repeated_keys += 1;
                }
            }
            _ => {}
        }
    }

    fn record_size(&mut self, request: &Request, reply: &Response) {
        let (kind, size) = match (request, reply) {
            (Request::LLen { .. }, Response::Integer(n)) => ("list", *n as usize),
            (Request::SCard { .. }, Response::Integer(n)) => ("set", *n as usize),
            (Request::ZCard { .. }, Response::Integer(n)) => ("zset", *n as usize),
            (Request::XLen { .. }, Response::Integer(n)) => ("stream", *n as usize),
            (Request::HGetAll { .. }, Response::Array(items)) => ("hash", items.len() / 2),
            (Request::HLen { .. }, Response::Integer(n)) => ("hash", *n as usize),
            (Request::StrLen { .. }, Response::Integer(n)) => ("string bytes", *n as usize),
            (Request::Get { .. }, Response::String(Some(text))) => ("string bytes", text.len()),
            _ => return,
        };
        let largest = self.largest.entry(kind).or_default();
        *largest = (*largest).max(size);
    }

    fn merge(&mut self, other: &Stats) {
        for (name, count) in &other.commands {
            *self.commands.entry(name).or_default() += count;
        }
        for (kind, size) in &other.largest {
            let largest = self.largest.entry(kind).or_default();
            *largest = (*largest).max(*size);
        }
        self.error_replies += other.error_replies;
        self.wrong_type_replies += other.wrong_type_replies;
        self.reserved_key_replies += other.reserved_key_replies;
        self.overflow_replies += other.overflow_replies;
        self.nil_replies += other.nil_replies;
        self.stream_ids_given += other.stream_ids_given;
        self.stream_ids_made_canonical += other.stream_ids_made_canonical;
        self.stream_sequences_given += other.stream_sequences_given;
        self.stream_ids_too_small += other.stream_ids_too_small;
        self.stream_ids_invalid += other.stream_ids_invalid;
        self.stream_ids_zero += other.stream_ids_zero;
        self.stream_ids_exhausted += other.stream_ids_exhausted;
        self.stream_sequence_rollovers += other.stream_sequence_rollovers;
        self.nan_scores_refused += other.nan_scores_refused;
        self.deletes_with_repeated_keys += other.deletes_with_repeated_keys;
        self.audits += other.audits;
        self.reopens += other.reopens;
        self.checks += other.checks;
        self.conversions += other.conversions;
        self.emptied += other.emptied;
        self.teardowns += other.teardowns;
        self.churn_requests += other.churn_requests;
        self.churn_compactions += other.churn_compactions;
        self.recreated += other.recreated;
        self.most_collections = self.most_collections.max(other.most_collections);
        self.most_elements = self.most_elements.max(other.most_elements);
        self.scan_calls += other.scan_calls;
        self.scan_walks += other.scan_walks;
        self.scan_multi_call_walks += other.scan_multi_call_walks;
        self.scan_longest_walk = self.scan_longest_walk.max(other.scan_longest_walk);
        for (kind, walks) in &other.scan_large_walks {
            *self.scan_large_walks.entry(kind).or_default() += walks;
        }
        self.scan_resumed += other.scan_resumed;
        self.scan_extended_calls += other.scan_extended_calls;
        self.scan_invalid_cursors += other.scan_invalid_cursors;
        self.scan_invalid_counts += other.scan_invalid_counts;
    }

    fn summary(&self) -> String {
        format!(
            "{} commands, {} error replies ({} wrong type, {} reserved key, {} overflow, {} NaN score), {} nil, \
             stream IDs: {} given ({} made canonical, {} as <ms>-*, {} rollovers), {} too small, {} invalid, {} zero, \
             {} exhausted; {} DEL with a repeated key, {} audits, {} reopens, largest {:?}; per-element: {} checks, \
             {} conversions, {} emptied, {} torn down, {} keys converted again, at most {} collections and {} elements, \
             {} compactions of a churned collection asked for and {} finished; \
             scans: {} calls, {} complete walks ({} of several calls, the longest {} calls, over 128 elements {:?}), \
             {} resumed from a made-up cursor, {} calls past COUNT for a long member, {} invalid cursors, {} invalid counts",
            self.commands.values().sum::<usize>(),
            self.error_replies,
            self.wrong_type_replies,
            self.reserved_key_replies,
            self.overflow_replies,
            self.nan_scores_refused,
            self.nil_replies,
            self.stream_ids_given,
            self.stream_ids_made_canonical,
            self.stream_sequences_given,
            self.stream_sequence_rollovers,
            self.stream_ids_too_small,
            self.stream_ids_invalid,
            self.stream_ids_zero,
            self.stream_ids_exhausted,
            self.deletes_with_repeated_keys,
            self.audits,
            self.reopens,
            self.largest,
            self.checks,
            self.conversions,
            self.emptied,
            self.teardowns,
            self.recreated,
            self.most_collections,
            self.most_elements,
            self.churn_requests,
            self.churn_compactions,
            self.scan_calls,
            self.scan_walks,
            self.scan_multi_call_walks,
            self.scan_longest_walk,
            self.scan_large_walks,
            self.scan_resumed,
            self.scan_extended_calls,
            self.scan_invalid_cursors,
            self.scan_invalid_counts
        )
    }
}

/// The two engines disagreed.
#[derive(Debug)]
struct Mismatch {
    seed: u64,
    /// How many commands the run was asked for.
    steps: usize,
    /// The generated command at which the difference showed: the failing
    /// command itself, or for an audit the number of commands run before it.
    index: usize,
    /// `command`, `audit`, `check`, `reopen` or `backup`.
    phase: &'static str,
    labels: (&'static str, &'static str),
    request: String,
    left: String,
    right: String,
    detail: Option<String>,
    /// The generated commands before the failure, oldest first.
    history: Vec<String>,
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "differential mismatch: seed {}, command index {}, phase {}", self.seed, self.index, self.phase)?;
        writeln!(f, "  request: {}", self.request)?;
        writeln!(f, "  left  ({}): {}", self.labels.0, self.left)?;
        writeln!(f, "  right ({}): {}", self.labels.1, self.right)?;
        if let Some(detail) = &self.detail {
            writeln!(f, "  {}", detail)?;
        }
        writeln!(f, "  the {} commands before it (index, clock, request):", self.history.len())?;
        for line in &self.history {
            writeln!(f, "    {}", line)?;
        }
        write!(
            f,
            "  replay: run the seeded comparison test with DISKDB_DIFF_SEED={} DISKDB_DIFF_STEPS={}",
            self.seed, self.steps
        )
    }
}

struct Harness {
    config: RunConfig,
    clock: Arc<ManualClock>,
    left: Side,
    right: Side,
    stats: Stats,
    history: VecDeque<(usize, u64, Request)>,
}

type Checked<T> = std::result::Result<T, Box<Mismatch>>;

impl Harness {
    fn mismatch(&self, index: usize, phase: &'static str, request: String, left: String, right: String, detail: Option<String>) -> Box<Mismatch> {
        Box::new(Mismatch {
            seed: self.config.seed,
            steps: self.config.steps,
            index,
            phase,
            labels: (self.left.spec.label, self.right.spec.label),
            request,
            left,
            right,
            detail,
            history: self
                .history
                .iter()
                .map(|(index, now_ms, request)| format!("{:>6} @{} {}", index, now_ms, show(request)))
                .collect(),
        })
    }

    /// Run one request on both sides and require the same reply. Returns the
    /// reply in its canonical form.
    async fn compare(&mut self, index: usize, phase: &'static str, request: Request) -> Checked<Response> {
        let left = canonical(&request, self.left.run(request.clone()).await, &self.config.comparison);
        let right = self.right.run(request.clone()).await;
        let disorder = unsorted_on_right(&request, &right, &self.config.comparison)
            .or_else(|| repeated_on_right(&request, &right, &self.config.comparison));
        if let Some(disorder) = disorder {
            let detail = format!("{} must reply in ascending order: {}", self.right.spec.label, disorder);
            return Err(self.mismatch(index, phase, show(&request), show(&left), show(&right), Some(detail)));
        }
        let right = canonical(&request, right, &self.config.comparison);
        if left != right {
            let detail = first_difference(&left, &right);
            return Err(self.mismatch(index, phase, show(&request), show(&left), show(&right), detail));
        }
        self.stats.record_size(&request, &left);
        Ok(left)
    }

    async fn command(&mut self, index: usize, step: Step) -> Checked<()> {
        self.clock.set(step.now_ms);
        let reply = self.compare(index, "command", step.request.clone()).await?;
        self.stats.record_command(&step.request, &reply);
        if scan_parts(&step.request).is_some() {
            if self.config.follow_walks {
                self.walk(index, "walk", step.request.clone(), reply).await?;
            } else {
                self.stats.scan_calls += 1;
            }
        }
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back((index, step.now_ms, step.request));
        Ok(())
    }

    /// Follow a cursor command to the end of its walk: call it again with
    /// each cursor it replies with until that is `0`, on both sides, and
    /// return every call with its reply, the given first one included.
    ///
    /// Every call must obey the rules of `diskdb::scan` (ascending, after
    /// the cursor, `COUNT` elements, the cursor naming the last one), and a
    /// walk that started at cursor 0 must return exactly what reading the
    /// collection at once returns. Nothing changes the database meanwhile,
    /// so "exactly once" is the rule. Only the first call may be refused
    /// (wrong type, reserved key, bad cursor or count).
    async fn walk(&mut self, index: usize, phase: &'static str, first: Request, first_reply: Response) -> Checked<Vec<(Request, Response)>> {
        let (kind, key, start, count) = match scan_parts(&first) {
            Some((kind, key, start, count)) => (kind, key.to_string(), start.to_string(), count),
            None => panic!("{:?} is not a cursor command", first),
        };
        let limit = count.unwrap_or(scan::DEFAULT_COUNT);
        let mut after = match Position::parse(&start) {
            Some(Position::After(member)) => Some(member),
            _ => None,
        };
        let mut calls: Vec<(Request, Response)> = Vec::new();
        let mut walked: Vec<String> = Vec::new();
        let (mut request, mut reply) = (first, first_reply);
        loop {
            self.stats.scan_calls += 1;
            let Some((next, elements)) = scan_reply(&reply) else {
                if calls.is_empty() && matches!(reply, Response::Error(_)) {
                    calls.push((request, reply));
                    return Ok(calls);
                }
                let detail = "not the reply of a cursor command, or an error in the middle of a walk".to_string();
                return Err(self.mismatch(index, phase, show(&request), show(&reply), show(&reply), Some(detail)));
            };
            if let Some(fault) = page_fault(kind, limit, after.as_deref(), &next, &elements) {
                let detail = format!("both sides agree, but the call breaks a rule of the walk: {}", fault);
                return Err(self.mismatch(index, phase, show(&request), show(&reply), show(&reply), Some(detail)));
            }
            if elements.len() / kind.width() > limit {
                self.stats.scan_extended_calls += 1;
            }
            if let Some(last) = elements.iter().step_by(kind.width()).last() {
                after = Some(last.as_bytes().to_vec());
            }
            walked.extend(elements);
            calls.push((request.clone(), reply));
            if next == scan::FINISHED {
                break;
            }
            if calls.len() > 20_000 {
                let detail = format!("the walk has not ended after {} calls", calls.len());
                return Err(self.mismatch(index, phase, show(&request), String::new(), String::new(), Some(detail)));
            }
            request = kind.request(&key, &next, count);
            reply = self.compare(index, phase, request.clone()).await?;
        }
        if start != scan::FINISHED {
            if !walked.is_empty() {
                self.stats.scan_resumed += 1;
            }
            return Ok(calls);
        }
        // A whole walk: the same elements as one read of everything.
        let read = kind.full_read(&key);
        let whole = kind.in_walk_order(self.compare(index, phase, read.clone()).await?);
        let walked_len = walked.len();
        let walked = string_array(walked);
        if whole != walked {
            let detail = first_difference(&whole, &walked)
                .map(|difference| format!("the walk by {:?} did not return what the read does: {}", calls[0].0, difference));
            return Err(self.mismatch(index, phase, show(&read), show(&whole), show(&walked), detail));
        }
        self.stats.scan_walks += 1;
        self.stats.scan_longest_walk = self.stats.scan_longest_walk.max(calls.len());
        if calls.len() > 1 {
            self.stats.scan_multi_call_walks += 1;
            if walked_len / kind.width() > DEFAULT_INLINE_MAX_ENTRIES {
                *self.stats.scan_large_walks.entry(kind.name()).or_default() += 1;
            }
        }
        Ok(calls)
    }

    /// Compare the type and the whole contents of every key, through every
    /// read command, and return what was read. A `deep` audit also reads
    /// every possible member of each collection one at a time, and windows
    /// of the ordered types.
    async fn audit(&mut self, index: usize, deep: bool) -> Checked<Vec<(Request, Response)>> {
        self.stats.audits += 1;
        let mut seen = Vec::new();
        let probes = if deep { all_tokens() } else { Vec::new() };
        for key in KEYS.iter().chain(RESERVED_KEYS.iter()) {
            let key = key.to_string();
            let mut requests = vec![
                Request::Type { key: key.clone() },
                Request::Exists { keys: vec![key.clone()] },
                // Every read is sent whatever the key holds, so the reply to
                // a read of the wrong type is compared too.
                Request::Get { key: key.clone() },
                Request::LRange { key: key.clone(), start: 0, stop: -1 },
                Request::LLen { key: key.clone() },
                Request::SMembers { key: key.clone() },
                Request::SCard { key: key.clone() },
                Request::HGetAll { key: key.clone() },
                Request::ZRange { key: key.clone(), start: 0, stop: -1, with_scores: true },
                Request::ZRange { key: key.clone(), start: 0, stop: -1, with_scores: false },
                Request::ZCard { key: key.clone() },
                Request::JsonGet { key: key.clone(), path: "$".to_string() },
                Request::XRange { key: key.clone(), start: "-".to_string(), end: "+".to_string(), count: None },
                Request::XLen { key: key.clone() },
            ];
            let mut next = 0;
            while next < requests.len() {
                let request = requests[next].clone();
                next += 1;
                let reply = self.compare(index, "audit", request.clone()).await?;
                if deep {
                    if let (Request::Type { .. }, Response::String(Some(kind))) = (&request, &reply) {
                        requests.extend(point_reads(&key, kind, &probes));
                    }
                }
                seen.push((request, reply));
            }
            // A complete walk with each cursor command, whatever the key
            // holds. The count changes from one audit to the next, and is
            // the same before and after a reopen, so the cursors of a walk
            // are compared across the reopen too.
            let mut counts = vec![Some([3, 7, 1, 10][(index / AUDIT_EVERY) % 4])];
            if deep {
                counts.extend([None, Some(2), Some(100), Some(10_000)]);
            }
            for count in counts {
                for kind in ScanKind::ALL {
                    let request = kind.request(&key, scan::FINISHED, count);
                    let reply = self.compare(index, "audit", request.clone()).await?;
                    seen.extend(self.walk(index, "audit", request, reply).await?);
                }
            }
        }
        self.check(index)?;
        Ok(seen)
    }

    /// Run each engine's own consistency check, if it has one.
    fn check(&mut self, index: usize) -> Checked<()> {
        let found = [self.left.verify(&mut self.stats), self.right.verify(&mut self.stats)];
        if found.iter().all(|problems| problems.is_empty()) {
            return Ok(());
        }
        let describe = |problems: &Vec<String>| match problems.len() {
            0 => "consistent".to_string(),
            count => format!("{} problems: {}", count, problems.join("; ")),
        };
        Err(self.mismatch(
            index,
            "check",
            "each engine's own consistency check".to_string(),
            describe(&found[0]),
            describe(&found[1]),
            Some("the replies agreed, but what is stored breaks a rule of its format".to_string()),
        ))
    }

    /// Audit, close and reopen both databases, audit again, and require that
    /// nothing changed.
    async fn reopen_check(&mut self, index: usize, deep: bool) -> Checked<()> {
        let before = self.audit(index, deep).await?;
        // The audit ended with a check, so the counters are up to date.
        self.left.collect_counters(&mut self.stats);
        self.right.collect_counters(&mut self.stats);
        self.left.reopen(&self.clock);
        self.right.reopen(&self.clock);
        self.stats.reopens += 1;
        let after = self.audit(index, deep).await?;
        if let Some(at) = before.iter().zip(after.iter()).position(|(b, a)| b.1 != a.1) {
            return Err(self.mismatch(
                index,
                "reopen",
                show(&before[at].0),
                format!("before the reopen: {}", show(&before[at].1)),
                format!("after the reopen: {}", show(&after[at].1)),
                Some("both sides agree with each other, but the state did not survive a close and reopen".to_string()),
            ));
        }
        if before.len() != after.len() {
            return Err(self.mismatch(
                index,
                "reopen",
                "the whole audit".to_string(),
                format!("{} reads before the reopen", before.len()),
                format!("{} reads after the reopen", after.len()),
                None,
            ));
        }
        Ok(())
    }

    /// A successful backup replies with a path, which differs per side, so
    /// the generator never asks for one. Make one on each side here and
    /// compare what can be compared.
    async fn backup_check(&mut self, index: usize) -> Checked<()> {
        let request = Request::Backup { name: Some("final".to_string()) };
        let mut outcomes = Vec::new();
        for side in [&self.left, &self.right] {
            let reply = side.run(request.clone()).await;
            let outcome = match &reply {
                Response::String(Some(path)) if Path::new(path).is_dir() => {
                    format!("a directory named {:?}", Path::new(path).file_name().unwrap_or_default())
                }
                other => show(other),
            };
            outcomes.push(outcome);
        }
        *self.stats.commands.entry("BACKUP").or_default() += 1;
        if outcomes[0] != outcomes[1] || outcomes[0] != "a directory named \"final\"" {
            return Err(self.mismatch(index, "backup", show(&request), outcomes[0].clone(), outcomes[1].clone(), None));
        }
        Ok(())
    }
}

/// Reads of single members and of windows, for a key holding `kind`.
fn point_reads(key: &str, kind: &str, probes: &[String]) -> Vec<Request> {
    const WINDOWS: [(i64, i64); 10] =
        [(0, 0), (-1, -1), (1, 3), (-3, -1), (100, 200), (127, 129), (-130, -126), (5, 2), (-1000, 1000), (300, 400)];
    let key = || key.to_string();
    let mut requests = Vec::new();
    match kind {
        "list" => {
            requests.extend(WINDOWS.iter().map(|&(start, stop)| Request::LRange { key: key(), start, stop }));
        }
        "set" => {
            requests.extend(probes.iter().map(|probe| Request::SIsMember { key: key(), member: probe.clone() }));
        }
        "hash" => {
            for probe in probes {
                requests.push(Request::HGet { key: key(), field: probe.clone() });
                requests.push(Request::HExists { key: key(), field: probe.clone() });
            }
        }
        "zset" => {
            requests.extend(probes.iter().map(|probe| Request::ZScore { key: key(), member: probe.clone() }));
            for &(start, stop) in &WINDOWS {
                requests.push(Request::ZRange { key: key(), start, stop, with_scores: true });
            }
        }
        "stream" => {
            for count in [0, 1, 2, 129] {
                requests.push(Request::XRange { key: key(), start: "-".to_string(), end: "+".to_string(), count: Some(count) });
            }
            requests.push(Request::XRange { key: key(), start: "0".to_string(), end: "18446744073709551615".to_string(), count: None });
        }
        _ => {}
    }
    requests
}

/// Drive both engines with the commands of `config.seed` and compare
/// everything.
async fn run_differential(config: RunConfig, left: &EngineSpec, right: &EngineSpec) -> Checked<Stats> {
    let clock = Arc::new(ManualClock::new(0));
    let mut harness = Harness {
        config,
        left: Side::open(left, &clock),
        right: Side::open(right, &clock),
        clock,
        stats: Stats::default(),
        history: VecDeque::new(),
    };
    let mut generator = Generator::new(config.seed, config.generator);
    for index in 0..config.steps {
        harness.command(index, generator.next_step()).await?;
        let done = index + 1;
        if done.is_multiple_of(REOPEN_EVERY) {
            harness.reopen_check(done, false).await?;
        } else if done.is_multiple_of(AUDIT_EVERY) {
            harness.audit(done, false).await?;
        }
    }
    harness.reopen_check(config.steps, true).await?;
    harness.backup_check(config.steps).await?;
    Ok(harness.stats)
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("cannot build a runtime")
        .block_on(future)
}

// ---------------------------------------------------------------------------
// Test-only engines and storages
// ---------------------------------------------------------------------------

/// A storage that hands the executor a command engine: the seam a second
/// storage format will plug into. Everything else goes to the real storage.
struct SeamStorage {
    inner: Arc<dyn Storage>,
    engine: Box<dyn CommandEngine>,
}

#[async_trait]
impl Storage for SeamStorage {
    async fn get(&self, key: &str) -> Result<Option<DataType>> {
        self.inner.get(key).await
    }
    async fn set(&self, key: &str, value: DataType) -> Result<()> {
        self.inner.set(key, value).await
    }
    async fn delete(&self, key: &str) -> Result<bool> {
        self.inner.delete(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool> {
        self.inner.exists(key).await
    }
    async fn get_type(&self, key: &str) -> Result<Option<String>> {
        self.inner.get_type(key).await
    }
    async fn delete_multiple(&self, keys: &[String]) -> Result<usize> {
        self.inner.delete_multiple(keys).await
    }
    async fn exists_multiple(&self, keys: &[String]) -> Result<usize> {
        self.inner.exists_multiple(keys).await
    }
    async fn backup(&self, name: Option<&str>) -> Result<String> {
        self.inner.backup(name).await
    }
    async fn flush(&self) -> Result<()> {
        self.inner.flush().await
    }
    fn stats(&self) -> diskdb::storage::StorageStats {
        self.inner.stats()
    }
    async fn key_count(&self, now_ms: u64) -> Result<u64> {
        self.inner.key_count(now_ms).await
    }
    async fn key_page(&self, walk: diskdb::keyscan::KeyWalk) -> Result<diskdb::keyscan::KeyPage> {
        self.inner.key_page(walk).await
    }
    async fn set_strings(&self, pairs: Vec<(String, String)>) -> Result<()> {
        self.inner.set_strings(pairs).await
    }
    fn command_engine(&self) -> Option<&dyn CommandEngine> {
        Some(self.engine.as_ref())
    }
}

/// An engine that runs every request with format 1's code, and gives a wrong
/// reply to one of them.
struct TamperingEngine {
    format1: CommandExecutor,
    /// The clock the outer executor was built with.
    clock: Arc<ManualClock>,
    /// Requests seen so far, shared across reopens.
    calls: Arc<AtomicUsize>,
    /// Which request (counting from 0) gets the wrong reply, if any.
    tamper_with: Option<usize>,
}

#[async_trait]
impl CommandEngine for TamperingEngine {
    async fn execute(&self, request: Request, context: EngineContext<'_>) -> Result<Response> {
        assert_eq!(context.clock.now_ms(), self.clock.now_ms(), "the engine must be given the executor's clock");
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let reply = self.format1.execute(request).await;
        if self.tamper_with != Some(call) {
            return reply;
        }
        Ok(match reply {
            Ok(Response::Integer(n)) => Response::Integer(n.wrapping_add(1)),
            Ok(Response::String(Some(text))) => Response::String(Some(format!("{}!", text))),
            Ok(Response::Array(mut items)) => {
                items.push(Response::Integer(0));
                Response::Array(items)
            }
            Ok(Response::Ok) => Response::String(Some("OK".to_string())),
            Ok(Response::Null) | Ok(Response::String(None)) => Response::String(Some(String::new())),
            Ok(Response::Error(_)) | Err(_) => Response::Ok,
        })
    }
}

/// Format 1 reached through the engine seam. With `tamper_with`, one reply
/// is wrong.
fn format1_through_seam(label: &'static str, calls: Arc<AtomicUsize>, tamper_with: Option<usize>) -> EngineSpec {
    EngineSpec {
        label,
        open: Arc::new(move |path, clock| {
            let storage: Arc<dyn Storage> = open_format1_storage(path);
            let engine = TamperingEngine {
                format1: CommandExecutor::with_clock(storage.clone(), clock.clone()),
                clock: clock.clone(),
                calls: calls.clone(),
                tamper_with,
            };
            CommandExecutor::with_clock(Arc::new(SeamStorage { inner: storage, engine: Box::new(engine) }), clock)
        }),
        verify: None,
    }
}

/// A storage that reports one write as done without doing it.
struct ForgetfulStorage {
    inner: Arc<dyn Storage>,
    /// `set` calls seen so far, shared across reopens.
    sets: Arc<AtomicUsize>,
    /// The first `set` at or after this one that would change the stored
    /// value is dropped.
    drop_from: usize,
    dropped: Arc<AtomicUsize>,
}

#[async_trait]
impl Storage for ForgetfulStorage {
    async fn get(&self, key: &str) -> Result<Option<DataType>> {
        self.inner.get(key).await
    }
    async fn set(&self, key: &str, value: DataType) -> Result<()> {
        let call = self.sets.fetch_add(1, Ordering::SeqCst);
        if call >= self.drop_from
            && self.dropped.load(Ordering::SeqCst) == 0
            && self.inner.get(key).await?.as_ref() != Some(&value)
        {
            self.dropped.fetch_add(1, Ordering::SeqCst);
            return Ok(());
        }
        self.inner.set(key, value).await
    }
    async fn delete(&self, key: &str) -> Result<bool> {
        self.inner.delete(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool> {
        self.inner.exists(key).await
    }
    async fn get_type(&self, key: &str) -> Result<Option<String>> {
        self.inner.get_type(key).await
    }
    async fn delete_multiple(&self, keys: &[String]) -> Result<usize> {
        self.inner.delete_multiple(keys).await
    }
    async fn exists_multiple(&self, keys: &[String]) -> Result<usize> {
        self.inner.exists_multiple(keys).await
    }
    async fn backup(&self, name: Option<&str>) -> Result<String> {
        self.inner.backup(name).await
    }
    async fn flush(&self) -> Result<()> {
        self.inner.flush().await
    }
    fn stats(&self) -> diskdb::storage::StorageStats {
        self.inner.stats()
    }
    async fn key_count(&self, now_ms: u64) -> Result<u64> {
        self.inner.key_count(now_ms).await
    }
    async fn key_page(&self, walk: diskdb::keyscan::KeyWalk) -> Result<diskdb::keyscan::KeyPage> {
        self.inner.key_page(walk).await
    }
    // `set_strings` is the trait's own: one `set` per key, through the
    // `set` above.
}

fn forgetful_format1(drop_from: usize, dropped: Arc<AtomicUsize>) -> EngineSpec {
    let sets = Arc::new(AtomicUsize::new(0));
    EngineSpec {
        label: "format 1 that drops one write",
        open: Arc::new(move |path, clock| {
            let storage = ForgetfulStorage {
                inner: open_format1_storage(path),
                sets: sets.clone(),
                drop_from,
                dropped: dropped.clone(),
            };
            CommandExecutor::with_clock(Arc::new(storage), clock)
        }),
        verify: None,
    }
}

/// Format 1 that comes back empty after every reopen: each open uses a new
/// directory.
fn amnesiac_format1() -> EngineSpec {
    let opens = Arc::new(AtomicUsize::new(0));
    EngineSpec {
        label: "format 1 that forgets everything when reopened",
        open: Arc::new(move |path, clock| {
            let generation = opens.fetch_add(1, Ordering::SeqCst);
            let path = path.with_file_name(format!("db-generation-{}", generation));
            CommandExecutor::with_clock(open_format1_storage(&path), clock)
        }),
        verify: None,
    }
}

// ---------------------------------------------------------------------------
// Tests: the comparison itself
// ---------------------------------------------------------------------------

fn seeds_and_steps() -> (Vec<u64>, usize) {
    let steps = env_number("DISKDB_DIFF_STEPS").map(|steps| steps as usize).unwrap_or(DEFAULT_STEPS);
    if let Some(seed) = env_number("DISKDB_DIFF_SEED") {
        return (vec![seed], steps);
    }
    let mut seeds = DEFAULT_SEEDS.to_vec();
    let mut more = Rng(0x5EED_5EED);
    for _ in 0..env_number("DISKDB_DIFF_EXTRA_SEEDS").unwrap_or(0) {
        seeds.push(more.next());
    }
    (seeds, steps)
}

#[test]
fn format1_matches_format1() {
    let (seeds, steps) = seeds_and_steps();
    let comparison = Comparison::from_env();
    let customized = seeds != DEFAULT_SEEDS || steps < DEFAULT_STEPS;
    let mut total = Stats::default();
    for &seed in &seeds {
        let started = std::time::Instant::now();
        let config = RunConfig { comparison, ..RunConfig::new(seed, steps) };
        match block_on(run_differential(config, &format1(), &format1())) {
            Ok(stats) => {
                println!("seed {}: {} in {:?}", seed, stats.summary(), started.elapsed());
                total.merge(&stats);
            }
            Err(mismatch) => panic!("{}", mismatch),
        }
    }
    println!("all {} seeds: {}", seeds.len(), total.summary());
    if customized {
        return;
    }

    // The run must have exercised what it exists to exercise. If a change to
    // the generator makes one of these fail, the generator got weaker.
    for name in ALL_COMMANDS {
        assert!(total.commands.get(name).copied().unwrap_or(0) > 0, "{} was never generated", name);
    }
    assert_eq!(total.commands.len(), ALL_COMMANDS.len(), "ALL_COMMANDS is missing a command: {:?}", total.commands.keys());
    assert!(total.wrong_type_replies > 100, "{}", total.summary());
    assert!(total.reserved_key_replies > 20, "{}", total.summary());
    assert!(total.overflow_replies > 0, "{}", total.summary());
    assert!(total.nil_replies > 100, "{}", total.summary());
    // Every outcome of the stream ID rule, the NaN rule and the DEL rule.
    assert!(total.stream_ids_given > 500, "{}", total.summary());
    assert!(total.stream_ids_made_canonical > 5, "{}", total.summary());
    assert!(total.stream_sequences_given > 5, "{}", total.summary());
    assert!(total.stream_sequence_rollovers > 5, "{}", total.summary());
    assert!(total.stream_ids_too_small > 50, "{}", total.summary());
    assert!(total.stream_ids_invalid > 20, "{}", total.summary());
    assert!(total.stream_ids_zero > 2, "{}", total.summary());
    assert!(total.stream_ids_exhausted > 2, "{}", total.summary());
    assert!(total.nan_scores_refused > 5, "{}", total.summary());
    assert!(total.deletes_with_repeated_keys > 5, "{}", total.summary());
    // The cursor commands: whole walks of one call and of many, calls from
    // cursors that no walk was given, calls that had to pass a member too
    // long for a cursor, and both argument errors.
    assert!(total.scan_walks > 1000, "{}", total.summary());
    assert!(total.scan_multi_call_walks > 200, "{}", total.summary());
    assert!(total.scan_longest_walk > 128, "{}", total.summary());
    assert!(total.scan_resumed > 10, "{}", total.summary());
    assert!(total.scan_extended_calls > 20, "{}", total.summary());
    assert!(total.scan_invalid_cursors > 20, "{}", total.summary());
    assert!(total.scan_invalid_counts > 15, "{}", total.summary());
    // The planned format changes encoding above 128 entries or 4096 bytes.
    for kind in ["list", "set", "hash", "zset", "stream"] {
        let largest = total.largest.get(kind).copied().unwrap_or(0);
        assert!(largest > 200, "the largest {} an audit saw had only {} entries", kind, largest);
    }
    assert!(total.largest.get("string bytes").copied().unwrap_or(0) > 4096, "{}", total.summary());
}

/// Storage format 1 against storage format 2: every reply and all state
/// must be the same, format 2 must return `SMEMBERS`, `HGETALL` and the
/// fields of each `XRANGE` entry in ascending order, and what format 2
/// stored must pass its own consistency checker at every audit and after
/// every reopen.
///
/// Each seed runs twice: with format 2's default thresholds, where only the
/// generator's bursts cross into the per-element encoding, and with small
/// ones, where nearly every set and hash does, over and over.
#[test]
fn format1_matches_format2() {
    let (seeds, steps) = seeds_and_steps();
    let variants: [(&str, fn() -> EngineSpec); 2] = [("default thresholds", format2), ("small thresholds", format2_small)];
    let mut totals = [Stats::default(), Stats::default()];
    for &seed in &seeds {
        for ((name, spec), total) in variants.iter().zip(totals.iter_mut()) {
            let started = std::time::Instant::now();
            let config = RunConfig { comparison: Comparison::SORTED_ON_RIGHT, ..RunConfig::new(seed, steps) };
            match block_on(run_differential(config, &format1(), &spec())) {
                Ok(stats) => {
                    println!("seed {}, {}: {} in {:?}", seed, name, stats.summary(), started.elapsed());
                    total.merge(&stats);
                }
                Err(mismatch) => panic!("with {}: {}", name, mismatch),
            }
        }
    }
    for ((name, _), total) in variants.iter().zip(&totals) {
        println!("all {} seeds, {}: {}", seeds.len(), name, total.summary());
    }
    if seeds != DEFAULT_SEEDS || steps < DEFAULT_STEPS {
        return;
    }
    // The generator's coverage is checked in `format1_matches_format1`, on
    // the same command streams. Here, that neither run was a short one, and
    // that the per-element encoding was really exercised: collections were
    // stored per element, emptied element by element (the only way back to
    // inline: the key's next collection starts inline again), removed whole
    // by DEL, SET and the like, and converted again under the same key.
    for ((name, _), total) in variants.iter().zip(&totals) {
        assert_eq!(total.commands.len(), ALL_COMMANDS.len(), "{}: {:?}", name, total.commands.keys());
        assert!(total.reopens >= 2 * seeds.len(), "{}: {}", name, total.summary());
        assert_eq!(total.checks, total.audits, "{}: every audit must end with a consistency check", name);
        for kind in ["list", "set", "hash", "zset", "stream"] {
            let largest = total.largest.get(kind).copied().unwrap_or(0);
            assert!(largest > 200, "{}: the largest {} an audit saw had only {} entries", name, kind, largest);
        }
        // Walks of several calls over collections of more than 128
        // elements, which are stored per element with either setting.
        for kind in ScanKind::ALL {
            let walks = total.scan_large_walks.get(kind.name()).copied().unwrap_or(0);
            assert!(walks >= 10, "{}: only {} walks of several calls over a large {}", name, walks, kind.name());
        }
        assert!(total.scan_walks > 1000 && total.scan_multi_call_walks > 200, "{}: {}", name, total.summary());
    }
    let [default, small] = &totals;
    assert!(default.conversions >= MIN_DEFAULT.0, "default thresholds: {}", default.summary());
    assert!(default.emptied >= MIN_DEFAULT.1, "default thresholds: {}", default.summary());
    assert!(default.teardowns >= MIN_DEFAULT.2, "default thresholds: {}", default.summary());
    assert!(default.recreated >= MIN_DEFAULT.3, "default thresholds: {}", default.summary());
    assert!(default.most_elements > 300, "default thresholds: {}", default.summary());
    assert!(small.conversions >= MIN_SMALL.0, "small thresholds: {}", small.summary());
    assert!(small.emptied >= MIN_SMALL.1, "small thresholds: {}", small.summary());
    assert!(small.teardowns >= MIN_SMALL.2, "small thresholds: {}", small.summary());
    assert!(small.recreated >= MIN_SMALL.3, "small thresholds: {}", small.summary());
    assert!(small.most_collections >= 3, "small thresholds: {}", small.summary());
    // Small thresholds must do more of it than the default ones.
    assert!(small.conversions > default.conversions, "{} / {}", small.summary(), default.summary());
}

/// Format 1 against format 2 under every variant of [`tuning_variants`],
/// with the thresholds given: the same commands, comparison, audits,
/// reopens and consistency checks as [`format1_matches_format2`], on fewer
/// seeds (see the module documentation).
fn format1_matches_format2_under_every_setting(thresholds: Thresholds) {
    let (seeds, steps) = seeds_and_steps();
    let per_variant = if seeds.len() == 1 { 1 } else { 1 + (seeds.len() - DEFAULT_SEEDS.len()) / 10 };
    for (index, (name, tunings)) in tuning_variants().into_iter().enumerate() {
        let mut total = Stats::default();
        for round in 0..per_variant {
            // Each variant starts at another seed, so that the default run
            // goes through all of the fixed ones.
            let seed = seeds[(index + round * 7) % seeds.len()];
            let started = std::time::Instant::now();
            let config = RunConfig { comparison: Comparison::SORTED_ON_RIGHT, ..RunConfig::new(seed, steps) };
            let spec = format2_tuned_spec("format 2 under other settings", thresholds, tunings.clone());
            match block_on(run_differential(config, &format1(), &spec)) {
                Ok(stats) => {
                    println!("{}, seed {}: {} in {:?}", name, seed, stats.summary(), started.elapsed());
                    total.merge(&stats);
                }
                Err(mismatch) => panic!("with {} and {:?}: {}", name, thresholds, mismatch),
            }
        }
        if steps < DEFAULT_STEPS {
            continue;
        }
        // Every run reopened its databases, ended every audit with the
        // consistency checker, and used the per-element encoding.
        assert!(total.reopens >= 2 * per_variant, "{}: {}", name, total.summary());
        assert!(total.audits >= 10 * per_variant, "{}: {}", name, total.summary());
        assert_eq!(total.checks, total.audits, "{}: every audit must end with a consistency check", name);
        assert!(total.conversions >= 5 && total.teardowns >= 3, "{}: {}", name, total.summary());
        // The variant that is there for the compactions must have had some.
        if tunings.iter().all(|tuning| tuning.churn_compaction_limit == 1) {
            assert!(total.churn_requests >= 1, "{}: {}", name, total.summary());
        }
        if tunings.iter().all(|tuning| tuning.churn_compaction_limit == 0) {
            assert_eq!(total.churn_requests, 0, "{}: {}", name, total.summary());
        }
    }
}

#[test]
fn format1_matches_format2_under_every_setting_with_default_thresholds() {
    format1_matches_format2_under_every_setting(Thresholds::DEFAULT);
}

#[test]
fn format1_matches_format2_under_every_setting_with_small_thresholds() {
    format1_matches_format2_under_every_setting(Thresholds::SMALL);
}

/// The least the default run must do with per-element collections, for the
/// default and for the small thresholds: conversions to per-element,
/// collections emptied element by element, collections torn down whole,
/// and keys converted again after losing a per-element collection.
const MIN_DEFAULT: (u64, u64, u64, usize) = (25, 6, 15, 2);
const MIN_SMALL: (u64, u64, u64, usize) = (60, 15, 35, 8);

// ---------------------------------------------------------------------------
// Tests: the consistency check finds what replies cannot show
// ---------------------------------------------------------------------------

/// Storage format 2 with small thresholds whose database is damaged behind
/// its back, between the first close and the second open. `damage` gets the
/// stored records and the database, and returns whether it found something
/// to damage.
fn damaged_format2(damage: fn(&[(Vec<u8>, Vec<u8>)], &rocksdb::DB) -> bool) -> EngineSpec {
    format2_spec(
        "format 2 with a damaged database",
        Thresholds::SMALL,
        Arc::new(move |path, opens| {
            if opens != 1 {
                return;
            }
            let mut options = rocksdb::Options::default();
            options.create_if_missing(false);
            let db = rocksdb::DB::open(&options, path).unwrap();
            let records: Vec<(Vec<u8>, Vec<u8>)> = db
                .iterator(rocksdb::IteratorMode::Start)
                .map(|entry| entry.map(|(key, value)| (key.to_vec(), value.to_vec())).unwrap())
                .collect();
            assert!(damage(&records, &db), "found nothing to damage: use another seed");
            db.flush().unwrap();
        }),
    )
}

/// The first per-element set or hash among `records`: its key, expiry and body.
fn first_counted_collection(records: &[(Vec<u8>, Vec<u8>)]) -> Option<(&[u8], ValueType, Option<u64>, CountedBody)> {
    records.iter().find_map(|(key, value)| {
        if !matches!(keys::classify(key), KeyClass::Header) {
            return None;
        }
        let header = Header::decode(value).ok()?;
        match header.per_element().ok()?? {
            PerElementBody::Counted(body) if matches!(header.value_type, ValueType::Set | ValueType::Hash) => {
                Some((key.as_slice(), header.value_type, header.expiry_ms, body))
            }
            _ => None,
        }
    })
}

fn damaged_run(seed: u64, damage: fn(&[(Vec<u8>, Vec<u8>)], &rocksdb::DB) -> bool) -> Mismatch {
    let config = RunConfig { comparison: Comparison::SORTED_ON_RIGHT, ..RunConfig::new(seed, 1500) };
    let mismatch = block_on(run_differential(config, &format1(), &damaged_format2(damage)))
        .expect_err("damage to the database went unnoticed");
    assert_eq!(mismatch.index, REOPEN_EVERY, "the damage was done at the first reopen: {}", mismatch);
    *mismatch
}

#[test]
fn an_element_that_belongs_to_no_collection_is_caught_by_the_check() {
    // No command can reach it, so no reply shows it.
    let mismatch = damaged_run(1, |_, db| {
        db.put(keys::element_key(900, keys::PART_MAIN, b"orphan"), b"").unwrap();
        true
    });
    assert_eq!(mismatch.phase, "check", "{}", mismatch);
    assert!(mismatch.right.contains("900"), "{}", mismatch);
}

#[test]
fn a_wrong_count_in_a_header_is_caught() {
    let mismatch = damaged_run(1, |records, db| {
        let Some((key, value_type, expiry_ms, body)) = first_counted_collection(records) else {
            return false;
        };
        let wrong = PerElementBody::Counted(CountedBody { cid: body.cid, count: body.count + 1 });
        db.put(key, per_element_record(value_type, expiry_ms, &wrong)).unwrap();
        true
    });
    // SCARD answers from the header, so the audit may see it first; HGETALL
    // and SMEMBERS do not, and then only the check does.
    assert!(mismatch.phase == "audit" || mismatch.phase == "check", "{}", mismatch);
}

#[test]
fn a_lost_element_is_caught() {
    let mismatch = damaged_run(1, |records, db| {
        let Some((_, _, _, body)) = first_counted_collection(records) else {
            return false;
        };
        let prefix = keys::part_prefix(body.cid, keys::PART_MAIN);
        let Some((element, _)) = records.iter().find(|(key, _)| key.starts_with(&prefix)) else {
            return false;
        };
        db.delete(element).unwrap();
        true
    });
    assert!(mismatch.phase == "audit" || mismatch.phase == "check", "{}", mismatch);
}

#[test]
fn a_collection_id_counter_that_went_backwards_is_caught_by_the_check() {
    // Every reply is still right; the next conversion would reuse an ID.
    let mismatch = damaged_run(1, |records, db| {
        if first_counted_collection(records).is_none() {
            return false;
        }
        db.put(keys::NEXT_CID_KEY, encode_next_cid(1)).unwrap();
        true
    });
    assert_eq!(mismatch.phase, "check", "{}", mismatch);
}

#[test]
fn a_reused_collection_id_is_caught_by_the_harness_itself() {
    // The engine's checker sees one moment; that an ID was used before is
    // something only the harness remembers. Feed it scripted inspections.
    let script: Arc<Mutex<VecDeque<Vec<(Vec<u8>, u64)>>>> = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![(b"a".to_vec(), 5)],
        vec![(b"a".to_vec(), 5), (b"b".to_vec(), 9)],
        // "a" lost its collection and has a new one: fine.
        vec![(b"a".to_vec(), 12), (b"b".to_vec(), 9)],
        // ID 5 again, for another key.
        vec![(b"c".to_vec(), 5)],
        // A new ID below one handed out before.
        vec![(b"d".to_vec(), 7)],
    ])));
    let spec = EngineSpec {
        verify: Some(Arc::new(move || Inspection {
            problems: Vec::new(),
            collections: script.lock().unwrap().pop_front().expect("the script is long enough"),
            elements: 0,
            counters: EngineCounters::default(),
        })),
        ..format1()
    };
    let clock = Arc::new(ManualClock::new(0));
    let mut side = Side::open(&spec, &clock);
    let mut stats = Stats::default();
    assert!(side.verify(&mut stats).is_empty());
    assert!(side.verify(&mut stats).is_empty());
    assert!(side.verify(&mut stats).is_empty());
    assert_eq!(stats.recreated, 1);
    let problems = side.verify(&mut stats);
    assert_eq!(problems.len(), 1, "{:?}", problems);
    assert!(problems[0].contains("belonged to key"), "{:?}", problems);
    let problems = side.verify(&mut stats);
    assert_eq!(problems.len(), 1, "{:?}", problems);
    assert!(problems[0].contains("is new but is below"), "{:?}", problems);
    assert_eq!(stats.checks, 5);
}

#[test]
fn the_command_stream_depends_only_on_the_seed() {
    let stream = |seed: u64, steps: usize| -> Vec<String> {
        let mut generator = Generator::new(seed, GeneratorOptions::default());
        (0..steps).map(|_| format!("{:?}", generator.next_step())).collect()
    };
    let short = stream(7, 300);
    let long = stream(7, 900);
    assert_eq!(short, stream(7, 300));
    assert_eq!(short[..], long[..300], "command i must not depend on how many steps are run");
    assert_ne!(short, stream(8, 300));
}

#[test]
fn the_generator_produces_the_inputs_the_line_protocol_could_not() {
    let mut generator = Generator::new(11, GeneratorOptions::default());
    let commands: Vec<String> = (0..20_000).map(|_| format!("{:?}", generator.next_step().request)).collect();
    let any = |needle: &str| commands.iter().any(|command| command.contains(needle));
    assert!(any("key: \"\""), "the empty key");
    assert!(any("key: \"k sp\""), "a key with a space");
    assert!(any("key: \"k\\r\\nlf\""), "a key with a line break");
    assert!(any("key: \"k\\0nul\""), "a key with an interior NUL");
    assert!(any("key: \"\\0"), "a reserved key");
    assert!(any("members: [\"\""), "an empty member");
    assert!(any("\"nul\\0mid\""), "a member with an interior NUL");
    assert!(any("\"line\\r\\nbreak\""), "a member with a line break");
    assert!(any("NaN"), "a NaN score");
    assert!(commands.iter().any(|command| command.starts_with("LPop") && command.contains("count: Some(0)")), "a pop of no items");
    assert!(commands.iter().any(|command| command.contains("Pop {") && command.contains("count: Some(18446744073709551615)")), "a pop of everything");
    assert!(commands.iter().any(|command| command.starts_with("LPop") && command.contains("count: None")), "a pop without a count");
    let repeated_field = |command: &String| {
        command.starts_with("XAdd") && command.matches("(\"z\", ").count() >= 2
    };
    assert!(commands.iter().any(repeated_field), "a stream entry that names a field twice");
    assert!(any("fields: [(\"z\", "), "a stream entry whose fields are not in ascending order");
    assert!(any("inf"), "an infinite score");
    assert!(any("-9223372036854775808"), "the smallest integer");
    assert!(any("id: \"*\""), "an automatic stream ID");
    let xadd_id = |wanted: &dyn Fn(&str) -> bool| {
        let mut generator = Generator::new(11, GeneratorOptions::default());
        (0..20_000).any(|_| matches!(generator.next_step().request, Request::XAdd { id, .. } if wanted(&id)))
    };
    assert!(xadd_id(&|id| matches!(XAddId::parse(id), Ok(XAddId::Explicit(_)))), "an explicit stream ID");
    assert!(xadd_id(&|id| matches!(XAddId::parse(id), Ok(XAddId::AutoSeq(_)))), "a stream ID of the form <ms>-*");
    assert!(xadd_id(&|id| id.starts_with("00") && XAddId::parse(id).is_ok()), "a valid stream ID with leading zeros");
    assert!(xadd_id(&|id| id.starts_with('+') && XAddId::parse(id).is_ok()), "a valid stream ID with a plus sign");
    assert!(xadd_id(&|id| id == "0-0"), "the stream ID 0-0");
    assert!(xadd_id(&|id| id == "abc"), "a stream ID that is not one");
    assert!(xadd_id(&|id| id == "18446744073709551616-0"), "a stream ID beyond 64 bits");
    assert!(xadd_id(&|id| id == "18446744073709551615-18446744073709551615"), "the greatest stream ID");
    // The last sequence number of a millisecond, directly followed by `*`.
    let mut generator = Generator::new(11, GeneratorOptions::default());
    let requests: Vec<Request> = (0..20_000).map(|_| generator.next_step().request).collect();
    assert!(
        requests.windows(2).any(|pair| matches!(
            (&pair[0], &pair[1]),
            (Request::XAdd { key: first, id: full, .. }, Request::XAdd { key: second, id: next, .. })
                if first == second && full.ends_with("-18446744073709551615") && next == "*"
        )),
        "a full sequence number followed by an automatic ID"
    );
    assert!(
        requests.iter().any(|request| matches!(request, Request::Del { keys }
            if keys.iter().collect::<std::collections::BTreeSet<_>>().len() < keys.len())),
        "DEL with a repeated key"
    );
    let bound = |wanted: &dyn Fn(&str, &str) -> bool| {
        requests.iter().any(|request| matches!(request, Request::XRange { start, end, .. } if wanted(start, end)))
    };
    assert!(bound(&|start, end| start == "-" && end == "+"), "XRANGE - +");
    assert!(bound(&|start, end| !start.contains('-') && start.parse::<u64>().is_ok() && parse_stream_range(start, end).is_ok()), "an XRANGE start without a sequence number");
    assert!(bound(&|start, end| !end.contains('-') && end.parse::<u64>().is_ok() && parse_stream_range(start, end).is_ok()), "an XRANGE end without a sequence number");
    assert!(bound(&|start, end| parse_stream_range(start, end).is_err()), "an invalid XRANGE bound");
    assert!(any("(\"\", "), "an empty stream field name (odd seeds)");
    let mut even = Generator::new(12, GeneratorOptions::default());
    assert!(
        (0..20_000).any(|_| matches!(even.next_step().request, Request::XAdd { id, .. } if id.is_empty())),
        "an empty stream ID (even seeds)"
    );
}

fn strings(items: &[&str]) -> Response {
    string_array(items.iter().map(|item| item.to_string()))
}

#[test]
fn order_insensitive_comparison_ignores_only_order() {
    let any = Comparison::ANY_ORDER;
    let exact = Comparison::EXACT_ORDER;
    let key = || "k".to_string();

    let smembers = Request::SMembers { key: key() };
    assert_eq!(canonical(&smembers, strings(&["b", "a", ""]), &any), strings(&["", "a", "b"]));
    assert_eq!(canonical(&smembers, strings(&["b", "a"]), &exact), strings(&["b", "a"]));
    assert_ne!(
        canonical(&smembers, strings(&["a", "b"]), &any),
        canonical(&smembers, strings(&["a", "c"]), &any)
    );

    let hgetall = Request::HGetAll { key: key() };
    assert_eq!(
        canonical(&hgetall, strings(&["z", "1", "a", "2"]), &any),
        strings(&["a", "2", "z", "1"])
    );
    // A swapped field and value is not a reordering.
    assert_ne!(
        canonical(&hgetall, strings(&["a", "1"]), &any),
        canonical(&hgetall, strings(&["1", "a"]), &any)
    );

    let xrange = Request::XRange { key: key(), start: "-".to_string(), end: "+".to_string(), count: None };
    let one_way = strings(&["5-0", "f1", "f0", "f0", "", "", "x", "abc", "f", "v"]);
    let other_way = strings(&["5-0", "", "x", "f0", "", "f1", "f0", "abc", "f", "v"]);
    // Neither the order of the entries nor that of an entry's fields is
    // ever ignored: both are data.
    for comparison in [&any, &exact, &Comparison::SORTED_ON_RIGHT] {
        assert_eq!(canonical(&xrange, one_way.clone(), comparison), one_way);
        assert_ne!(canonical(&xrange, one_way.clone(), comparison), canonical(&xrange, other_way.clone(), comparison));
        assert_ne!(
            canonical(&xrange, strings(&["1-0", "f", "v", "2-0", "f", "v"]), comparison),
            canonical(&xrange, strings(&["2-0", "f", "v", "1-0", "f", "v"]), comparison)
        );
        // A repeated field is not the field once.
        assert_ne!(
            canonical(&xrange, strings(&["1-0", "f", "v", "f", "v"]), comparison),
            canonical(&xrange, strings(&["1-0", "f", "v"]), comparison)
        );
        assert_eq!(unsorted_on_right(&xrange, &other_way, comparison), None);
    }

    // Orders that a command does define are never touched.
    let lrange = Request::LRange { key: key(), start: 0, stop: -1 };
    assert_eq!(canonical(&lrange, strings(&["b", "a"]), &any), strings(&["b", "a"]));
    // An error is compared as it is, and a nil string is a null.
    assert_eq!(canonical(&smembers, Response::Error("x".to_string()), &any), Response::Error("x".to_string()));
    assert_eq!(canonical(&lrange, Response::String(None), &any), Response::Null);
}

#[test]
fn sorted_on_right_checks_the_order_of_the_right_hand_reply_only() {
    let sorted = Comparison::SORTED_ON_RIGHT;
    let key = || "k".to_string();
    let disorder = |request: &Request, reply: &Response, comparison: &Comparison| {
        unsorted_on_right(request, reply, comparison).or_else(|| repeated_on_right(request, reply, comparison))
    };

    let smembers = Request::SMembers { key: key() };
    assert_eq!(disorder(&smembers, &strings(&["", "a", "b"]), &sorted), None);
    assert_eq!(disorder(&smembers, &strings(&[]), &sorted), None);
    assert!(disorder(&smembers, &strings(&["b", "a"]), &sorted).is_some());
    assert!(disorder(&smembers, &strings(&["a", "a"]), &sorted).is_some());
    // Bytes, not characters or case-folded text: "B" (0x42) < "a" (0x61) < "é" (0xc3 ..).
    assert_eq!(disorder(&smembers, &strings(&["B", "a", "é"]), &sorted), None);
    assert!(disorder(&smembers, &strings(&["a", "B"]), &sorted).is_some());
    // The other modes promise nothing about either side.
    assert_eq!(disorder(&smembers, &strings(&["b", "a"]), &Comparison::ANY_ORDER), None);
    assert_eq!(disorder(&smembers, &strings(&["b", "a"]), &Comparison::EXACT_ORDER), None);
    // The left-hand reply is still compared as a set.
    assert_eq!(canonical(&smembers, strings(&["b", "a"]), &sorted), strings(&["a", "b"]));

    let hgetall = Request::HGetAll { key: key() };
    assert_eq!(disorder(&hgetall, &strings(&["a", "9", "b", "1"]), &sorted), None);
    assert!(disorder(&hgetall, &strings(&["b", "1", "a", "9"]), &sorted).is_some());
    assert!(disorder(&hgetall, &strings(&["a", "1", "a", "2"]), &sorted).is_some());

    let xrange = Request::XRange { key: key(), start: "-".to_string(), end: "+".to_string(), count: None };
    assert_eq!(disorder(&xrange, &strings(&["1-0", "f0", "b", "f1", "a", "2-0", "f0", "x"]), &sorted), None);
    // The fields of a stream entry are in written order, sorted or not.
    assert_eq!(disorder(&xrange, &strings(&["1-0", "f1", "a", "f0", "b", "f1", "c"]), &sorted), None);

    // An error or a reply of another shape is left to the comparison.
    assert_eq!(disorder(&smembers, &Response::Error("x".to_string()), &sorted), None);
    let lrange = Request::LRange { key: key(), start: 0, stop: -1 };
    assert_eq!(disorder(&lrange, &strings(&["b", "a"]), &sorted), None);
}

/// A right-hand engine that returns `SMEMBERS` in descending order.
struct ReversingEngine {
    inner: CommandExecutor,
}

#[async_trait]
impl CommandEngine for ReversingEngine {
    async fn execute(&self, request: Request, context: EngineContext<'_>) -> Result<Response> {
        let reverse = matches!(request, Request::SMembers { .. });
        let _ = context;
        Ok(match self.inner.execute(request).await? {
            Response::Array(mut items) if reverse => {
                items.reverse();
                Response::Array(items)
            }
            other => other,
        })
    }
}

#[test]
fn an_unsorted_reply_from_the_right_hand_engine_is_caught() {
    let reversing = EngineSpec {
        label: "format 2 with SMEMBERS reversed",
        open: Arc::new(|path, clock| {
            let storage: Arc<dyn Storage> = open_format2_storage(path);
            let inner = CommandExecutor::with_clock(storage.clone(), clock.clone());
            let seam = SeamStorage { inner: storage, engine: Box::new(ReversingEngine { inner }) };
            CommandExecutor::with_clock(Arc::new(seam), clock)
        }),
        verify: None,
    };
    // As sets the replies are equal, so only the order check can fail.
    let config = RunConfig { comparison: Comparison::SORTED_ON_RIGHT, ..RunConfig::new(6, 1500) };
    let mismatch = block_on(run_differential(config, &format1(), &reversing)).expect_err("the order was not checked");
    let report = mismatch.to_string();
    assert!(report.contains("must reply in ascending order"), "{}", report);
    assert!(report.contains("SMembers"), "{}", report);
    // The same engine passes when no order is promised.
    let config = RunConfig { comparison: Comparison::ANY_ORDER, ..RunConfig::new(6, 600) };
    block_on(run_differential(config, &format1(), &reversing)).unwrap_or_else(|mismatch| panic!("{}", mismatch));
}

// ---------------------------------------------------------------------------
// Tests: the harness can fail
// ---------------------------------------------------------------------------

#[test]
fn the_engine_seam_is_transparent() {
    let calls = Arc::new(AtomicUsize::new(0));
    let through_seam = format1_through_seam("format 1 through the engine seam", calls.clone(), None);
    let stats = block_on(run_differential(RunConfig::new(5, 1200), &format1(), &through_seam))
        .unwrap_or_else(|mismatch| panic!("{}", mismatch));
    // Every request on that side went through the engine.
    assert!(calls.load(Ordering::SeqCst) > 1200, "the engine saw {} requests", calls.load(Ordering::SeqCst));
    assert!(stats.reopens >= 2, "{}", stats.summary());
}

/// Whether the executor hands a request to the storage's engine. It answers
/// a request that fails its own argument checks itself.
fn reaches_the_engine(request: &Request) -> bool {
    match request {
        Request::ZAdd { members, .. } => !members.iter().any(|(score, _)| score.is_nan()),
        Request::XAdd { id, .. } => XAddId::parse(id).is_ok(),
        Request::XRange { start, end, .. } | Request::XRangeEntries { start, end, .. } => {
            parse_stream_range(start, end).is_ok()
        }
        // Answered from the executor's counters and the storage's report.
        Request::Info | Request::InfoSection { .. } | Request::DbSize | Request::Slowlog { .. } => false,
        // Answered by the executor from a walk over the storage's keys.
        Request::Scan { .. } | Request::Keys { .. } => false,
        Request::HScan { cursor, count, .. } | Request::SScan { cursor, count, .. } | Request::ZScan { cursor, count, .. } => {
            scan::arguments(cursor, *count).is_ok()
        }
        _ => true,
    }
}

#[test]
fn a_wrong_reply_is_caught_at_the_command_that_gave_it() {
    // Which generated commands the engine sees, in order. All are before
    // the first audit, so the engine's request N is the Nth of these.
    let mut generator = Generator::new(6, GeneratorOptions::default());
    let seen_by_engine: Vec<usize> =
        (0..AUDIT_EVERY).filter(|_| reaches_the_engine(&generator.next_step().request)).collect();
    for nth in [0, 77, seen_by_engine.len() - 1] {
        let tamper_with = seen_by_engine[nth];
        let wrong = format1_through_seam("format 1 with one wrong reply", Arc::new(AtomicUsize::new(0)), Some(nth));
        // Without the calls that continue a generated scan, which the
        // engine would see as well.
        let config = RunConfig { follow_walks: false, ..RunConfig::new(6, 600) };
        let mismatch = block_on(run_differential(config, &format1(), &wrong))
            .expect_err("a wrong reply went unnoticed");
        assert_eq!(mismatch.index, tamper_with, "{}", mismatch);
        assert_eq!(mismatch.phase, "command", "{}", mismatch);
        assert_eq!(mismatch.seed, 6);
        let report = mismatch.to_string();
        assert!(report.contains("seed 6") && report.contains(&format!("command index {}", tamper_with)), "{}", report);
        assert!(report.contains("DISKDB_DIFF_SEED=6"), "{}", report);
        assert_eq!(mismatch.history.len(), tamper_with.min(HISTORY), "{}", report);
    }
}

#[test]
fn a_wrong_reply_during_an_audit_is_caught() {
    // Request 250 is the first read of the first audit.
    let wrong = format1_through_seam("format 1 with one wrong reply", Arc::new(AtomicUsize::new(0)), Some(AUDIT_EVERY + 3));
    let config = RunConfig { follow_walks: false, ..RunConfig::new(6, 600) };
    let mismatch = block_on(run_differential(config, &format1(), &wrong))
        .expect_err("a wrong reply went unnoticed");
    assert_eq!((mismatch.phase, mismatch.index), ("audit", AUDIT_EVERY), "{}", mismatch);
}

#[test]
fn a_dropped_write_is_caught() {
    // A dropped write that the next command to the key overwrites leaves
    // no trace; the numbers are ones where the write that is dropped has
    // some effect later.
    for drop_from in [40, 450, 800] {
        let dropped = Arc::new(AtomicUsize::new(0));
        let forgetful = forgetful_format1(drop_from, dropped.clone());
        let outcome = block_on(run_differential(RunConfig::new(9, 2000), &format1(), &forgetful));
        assert_eq!(dropped.load(Ordering::SeqCst), 1, "no write was dropped from write {} on", drop_from);
        let mismatch = outcome.expect_err("a dropped write went unnoticed");
        println!("dropped a write from write {} on; caught in phase {} at command {}", drop_from, mismatch.phase, mismatch.index);
    }
}

#[test]
fn state_that_no_reply_revealed_is_caught_by_the_audit() {
    block_on(async {
        let clock = Arc::new(ManualClock::new(0));
        let config = RunConfig::new(0, 0);
        let mut harness = Harness {
            config,
                left: Side::open(&format1(), &clock),
            right: Side::open(&format1(), &clock),
            clock,
            stats: Stats::default(),
            history: VecDeque::new(),
        };
        harness.audit(0, true).await.unwrap_or_else(|mismatch| panic!("{}", mismatch));

        // One side has a member the other lacks, in a collection too large
        // to spot it by eye.
        for side in [&harness.left, &harness.right] {
            let members = (0..300).map(|n| format!("e{}", n)).collect();
            side.run(Request::SAdd { key: "k2".to_string(), members }).await;
        }
        harness.audit(0, true).await.unwrap_or_else(|mismatch| panic!("{}", mismatch));
        harness.right.run(Request::SAdd { key: "k2".to_string(), members: vec!["nul\0mid".to_string()] }).await;
        let mismatch = harness.audit(0, false).await.expect_err("the audit missed a difference in state");
        assert_eq!(mismatch.phase, "audit");
        assert!(mismatch.request.contains("SMembers") || mismatch.request.contains("SCard"), "{}", mismatch);

        // Same contents, another type of key.
        harness.left.run(Request::SAdd { key: "k2".to_string(), members: vec!["nul\0mid".to_string()] }).await;
        harness.audit(0, true).await.unwrap_or_else(|mismatch| panic!("{}", mismatch));
        harness.left.run(Request::HSet { key: "k3".to_string(), field: String::new(), value: String::new() }).await;
        harness.right.run(Request::SAdd { key: "k3".to_string(), members: vec![String::new()] }).await;
        let mismatch = harness.audit(0, false).await.expect_err("the audit missed a difference in type");
        assert!(mismatch.request.contains("Type"), "{}", mismatch);
    });
}

#[test]
fn state_lost_across_a_reopen_is_caught() {
    // Both sides forget everything, so they agree with each other after the
    // reopen. Only the before-and-after comparison can see it.
    let mismatch = block_on(run_differential(RunConfig::new(3, 1200), &amnesiac_format1(), &amnesiac_format1()))
        .expect_err("losing the whole database on reopen went unnoticed");
    assert_eq!((mismatch.phase, mismatch.index), ("reopen", REOPEN_EVERY), "{}", mismatch);

    // One side forgets: the two sides disagree in the audit after the reopen.
    let mismatch = block_on(run_differential(RunConfig::new(3, 1200), &format1(), &amnesiac_format1()))
        .expect_err("losing one database on reopen went unnoticed");
    assert_eq!((mismatch.phase, mismatch.index), ("audit", REOPEN_EVERY), "{}", mismatch);
}

#[test]
fn exact_order_comparison_can_be_switched_on() {
    // Format 1 returns set members and hash fields in the iteration order of
    // a freshly built hash table, which differs from one read to the next.
    // Comparing order exactly therefore fails for two format-1 databases,
    // which shows that the option is honoured. An engine with a defined
    // order must pass it.
    let config = RunConfig { comparison: Comparison::EXACT_ORDER, ..RunConfig::new(1, 1000) };
    let mismatch = block_on(run_differential(config, &format1(), &format1()))
        .expect_err("two format-1 databases returned unordered replies in the same order throughout");
    assert!(
        ["SMembers", "HGetAll", "XRange"].iter().any(|name| mismatch.request.starts_with(name)),
        "{}",
        mismatch
    );
}

// ---------------------------------------------------------------------------
// Tests: the seam and the clock
// ---------------------------------------------------------------------------

/// An engine whose INCR is a deliberately slow read, then a write.
struct SlowIncrEngine {
    storage: Arc<dyn Storage>,
}

#[async_trait]
impl CommandEngine for SlowIncrEngine {
    async fn execute(&self, request: Request, _context: EngineContext<'_>) -> Result<Response> {
        let Request::Incr { key } = request else {
            return Ok(Response::Error("only INCR".to_string()));
        };
        let current: i64 = match self.storage.get(&key).await? {
            Some(DataType::String(text)) => text.parse().expect("a number"),
            _ => 0,
        };
        // Give every other task the chance to read the same value.
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
        self.storage.set(&key, DataType::String((current + 1).to_string())).await?;
        Ok(Response::Integer(current + 1))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_engine_runs_under_the_executors_key_locks() {
    let dir = TempDir::new().unwrap();
    let storage: Arc<dyn Storage> = open_format1_storage(&dir.path().join("db"));
    let engine = SlowIncrEngine { storage: storage.clone() };
    let executor = Arc::new(CommandExecutor::new(Arc::new(SeamStorage { inner: storage.clone(), engine: Box::new(engine) })));

    let mut tasks = Vec::new();
    for _ in 0..8 {
        let executor = executor.clone();
        tasks.push(tokio::spawn(async move {
            for _ in 0..50 {
                executor.execute(Request::Incr { key: "counter".to_string() }).await.unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    // Without the lock held around the engine, increments would be lost.
    assert_eq!(storage.get("counter").await.unwrap(), Some(DataType::String("400".to_string())));
}

#[test]
fn the_manual_clock_drives_automatic_stream_ids() {
    block_on(async {
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let side = Side::open(&format1(), &clock);
        let xadd = |id: &str| Request::XAdd {
            key: "s".to_string(),
            id: id.to_string(),
            fields: vec![("f".to_string(), "v".to_string())],
        };
        let id = |text: &str| Response::String(Some(text.to_string()));

        assert_eq!(side.run(xadd("*")).await, id("1700000000000-0"));
        // The clock stands still: the sequence number continues.
        assert_eq!(side.run(xadd("*")).await, id("1700000000000-1"));
        clock.advance(5);
        assert_eq!(side.run(xadd("*")).await, id("1700000000005-0"));
        // The clock goes back: IDs do not.
        clock.set(1_600_000_000_000);
        assert_eq!(side.run(xadd("*")).await, id("1700000000005-1"));
        // An explicit ID ahead of the clock is continued, too.
        assert_eq!(side.run(xadd("1800000000000-7")).await, id("1800000000000-7"));
        assert_eq!(side.run(xadd("*")).await, id("1800000000000-8"));
        // Text that is not an ID is refused and changes nothing.
        assert_eq!(side.run(xadd("free form")).await, error(INVALID_ID));
        assert_eq!(side.run(xadd("*")).await, id("1800000000000-9"));
        clock.set(0);
        assert_eq!(side.run(xadd("*")).await, id("1800000000000-10"));
    });
}

const INVALID_ID: &str = "ERR Invalid stream ID specified as stream command argument";
const ID_TOO_SMALL: &str = "ERR The ID specified in XADD is equal or smaller than the target stream top item";
const ID_ZERO: &str = "ERR The ID specified in XADD must be greater than 0-0";
const ID_EXHAUSTED: &str = "ERR The stream has exhausted the last possible ID, unable to add more items";

fn error(text: &str) -> Response {
    Response::Error(text.to_string())
}

fn xadd_to(key: &str, id: &str) -> Request {
    Request::XAdd { key: key.to_string(), id: id.to_string(), fields: vec![("f".to_string(), "v".to_string())] }
}

fn xrange_of(key: &str, start: &str, end: &str) -> Request {
    Request::XRange { key: key.to_string(), start: start.to_string(), end: end.to_string(), count: None }
}

/// The IDs of a flat `XRANGE` reply whose entries all have the one field `f`.
fn ids_of(reply: Response) -> Vec<String> {
    let items = string_items(reply).unwrap_or_else(|reply| panic!("not an array of strings: {:?}", reply));
    assert!(items.len().is_multiple_of(3), "{:?}", items);
    items.chunks(3).map(|entry| entry[0].clone()).collect()
}

#[test]
fn stream_ids_follow_the_redis_rule() {
    block_on(async {
        let clock = Arc::new(ManualClock::new(1_000));
        let side = Side::open(&format1(), &clock);
        let id = |text: &str| Response::String(Some(text.to_string()));

        // `0-0` is refused by name, however it is written; an empty stream
        // takes anything above it.
        for zero in ["0-0", "0", "00-00", "+0-0"] {
            assert_eq!(side.run(xadd_to("s", zero)).await, error(ID_ZERO), "{}", zero);
        }
        assert_eq!(side.run(Request::Type { key: "s".to_string() }).await, id("none"));
        assert_eq!(side.run(xadd_to("s", "0-1")).await, id("0-1"));
        // `<ms>` alone is `<ms>-0`.
        assert_eq!(side.run(xadd_to("s", "5")).await, id("5-0"));
        // Equal and smaller IDs are refused.
        for small in ["5-0", "5", "4-9", "0-1", "4-*", "0-*"] {
            assert_eq!(side.run(xadd_to("s", small)).await, error(ID_TOO_SMALL), "{}", small);
        }
        // `<ms>-*` continues the sequence of the last millisecond, and
        // starts a later millisecond at 0.
        assert_eq!(side.run(xadd_to("s", "5-*")).await, id("5-1"));
        assert_eq!(side.run(xadd_to("s", "5-*")).await, id("5-2"));
        assert_eq!(side.run(xadd_to("s", "9-*")).await, id("9-0"));
        // Leading zeros and a leading `+` are read as Redis reads them, and
        // the ID is stored and returned in canonical form.
        assert_eq!(side.run(xadd_to("s", "0010-1")).await, id("10-1"));
        assert_eq!(side.run(xadd_to("s", "+11-+02")).await, id("11-2"));
        assert_eq!(side.run(xadd_to("s", "012-*")).await, id("12-0"));
        assert_eq!(side.run(xadd_to("s", "013")).await, id("13-0"));
        // Not IDs.
        for invalid in [
            "", "abc", "-", "+", "-5", "5-", "-*", "*-*", "**", "*-1", "1-2-3", "1-2-*", " 14-1", "14-1 ", "14- 1",
            "14--1", "14--0", "14.0-1", "0x14-1", "(14-1", "18446744073709551616-0", "14-18446744073709551616",
            "18446744073709551616-*", "٥-١",
        ] {
            assert_eq!(side.run(xadd_to("s", invalid)).await, error(INVALID_ID), "{:?}", invalid);
        }
        // An ID is checked before the key: a key of another type, a missing
        // key and a reserved key all report the ID.
        side.run(Request::Set { key: "text".to_string(), value: "x".to_string() }).await;
        for key in ["text", "missing", "\0reserved"] {
            assert_eq!(side.run(xadd_to(key, "abc")).await, error(INVALID_ID), "{:?}", key);
            assert_eq!(side.run(xadd_to(key, "0-0")).await, error(ID_ZERO), "{:?}", key);
            assert_eq!(side.run(xrange_of(key, "abc", "+")).await, error(INVALID_ID), "{:?}", key);
            assert_eq!(side.run(xrange_of(key, "-", "5-*")).await, error(INVALID_ID), "{:?}", key);
        }
        assert!(matches!(side.run(xadd_to("text", "1-1")).await, Response::Error(e) if e.starts_with("WRONGTYPE")));
        assert_eq!(side.run(xrange_of("missing", "-", "+")).await, Response::Array(vec![]));

        // `*` takes the clock when it is ahead of the last ID.
        assert_eq!(side.run(xadd_to("s", "*")).await, id("1000-0"));
        assert_eq!(side.run(xadd_to("s", "1000-*")).await, id("1000-1"));
        assert_eq!(side.run(Request::XLen { key: "s".to_string() }).await, Response::Integer(11));
        assert_eq!(
            ids_of(side.run(xrange_of("s", "-", "+")).await),
            ["0-1", "5-0", "5-1", "5-2", "9-0", "10-1", "11-2", "12-0", "13-0", "1000-0", "1000-1"]
        );

        // Bounds: `<ms>` is the whole millisecond, numerals are read as in
        // XADD, and comparison is numeric (as text, "9-0" is above "10-1").
        assert_eq!(ids_of(side.run(xrange_of("s", "5", "5")).await), ["5-0", "5-1", "5-2"]);
        assert_eq!(ids_of(side.run(xrange_of("s", "5-1", "9")).await), ["5-1", "5-2", "9-0"]);
        assert_eq!(ids_of(side.run(xrange_of("s", "9", "10")).await), ["9-0", "10-1"]);
        assert_eq!(ids_of(side.run(xrange_of("s", "005-2", "+0011-01")).await), ["5-2", "9-0", "10-1"]);
        assert_eq!(ids_of(side.run(xrange_of("s", "1000-1", "+")).await), ["1000-1"]);
        assert_eq!(ids_of(side.run(xrange_of("s", "-", "0")).await), ["0-1"]);
        assert_eq!(ids_of(side.run(xrange_of("s", "0-0", "18446744073709551615-18446744073709551615")).await).len(), 11);
        // A start above the end, and the open bounds the wrong way round.
        assert_eq!(side.run(xrange_of("s", "9", "5")).await, Response::Array(vec![]));
        assert_eq!(side.run(xrange_of("s", "+", "-")).await, Response::Array(vec![]));
    });
}

#[test]
fn an_automatic_id_after_the_last_sequence_number_moves_to_the_next_millisecond() {
    block_on(async {
        let clock = Arc::new(ManualClock::new(1_000));
        let side = Side::open(&format1(), &clock);
        let id = |text: &str| Response::String(Some(text.to_string()));

        // The clock is behind the last ID, whose sequence number is full.
        assert_eq!(side.run(xadd_to("s", "2000-18446744073709551615")).await, id("2000-18446744073709551615"));
        assert_eq!(side.run(xadd_to("s", "2000-*")).await, error(ID_TOO_SMALL));
        assert_eq!(side.run(xadd_to("s", "*")).await, id("2001-0"));
        assert_eq!(side.run(xadd_to("s", "*")).await, id("2001-1"));
        // The clock shows the millisecond whose sequence number is full.
        clock.set(3_000);
        assert_eq!(side.run(xadd_to("s", "3000-18446744073709551615")).await, id("3000-18446744073709551615"));
        assert_eq!(side.run(xadd_to("s", "*")).await, id("3001-0"));

        // The last millisecond: its sequence can still be filled.
        assert_eq!(
            side.run(xadd_to("s", "18446744073709551615-18446744073709551613")).await,
            id("18446744073709551615-18446744073709551613")
        );
        assert_eq!(side.run(xadd_to("s", "*")).await, id("18446744073709551615-18446744073709551614"));
        assert_eq!(side.run(xadd_to("s", "18446744073709551615-*")).await, id("18446744073709551615-18446744073709551615"));
        // After the greatest possible ID nothing can be added, whatever the
        // ID asked for. An ID that is not one is still reported as such.
        for full in ["*", "18446744073709551615-*", "5-5", "18446744073709551615-18446744073709551615", "7-*"] {
            assert_eq!(side.run(xadd_to("s", full)).await, error(ID_EXHAUSTED), "{}", full);
        }
        assert_eq!(side.run(xadd_to("s", "abc")).await, error(INVALID_ID));
        assert_eq!(side.run(xadd_to("s", "0-0")).await, error(ID_ZERO));
        assert_eq!(side.run(Request::XLen { key: "s".to_string() }).await, Response::Integer(8));
        assert_eq!(
            ids_of(side.run(xrange_of("s", "18446744073709551615", "+")).await),
            [
                "18446744073709551615-18446744073709551613",
                "18446744073709551615-18446744073709551614",
                "18446744073709551615-18446744073709551615"
            ]
        );

        // A clock at 0 on an empty stream: `0-0` is never given.
        clock.set(0);
        assert_eq!(side.run(xadd_to("empty", "*")).await, id("0-1"));
        assert_eq!(side.run(xadd_to("empty2", "0-*")).await, id("0-1"));
        // A clock at the last millisecond.
        clock.set(u64::MAX);
        assert_eq!(side.run(xadd_to("late", "*")).await, id("18446744073709551615-0"));
        assert_eq!(side.run(xadd_to("late", "*")).await, id("18446744073709551615-1"));
    });
}

#[test]
fn del_counts_a_repeated_key_once_and_exists_counts_it_every_time() {
    block_on(async {
        let clock = Arc::new(ManualClock::new(0));
        let side = Side::open(&format1(), &clock);
        let keys = |names: &[&str]| names.iter().map(|name| name.to_string()).collect::<Vec<String>>();
        for key in ["a", "b", ""] {
            side.run(Request::Set { key: key.to_string(), value: "x".to_string() }).await;
        }
        assert_eq!(side.run(Request::Exists { keys: keys(&["a", "a", "b", "missing", "a"]) }).await, Response::Integer(4));
        assert_eq!(side.run(Request::Del { keys: keys(&["a", "a"]) }).await, Response::Integer(1));
        assert_eq!(side.run(Request::Del { keys: keys(&["a", "a"]) }).await, Response::Integer(0));
        assert_eq!(side.run(Request::Del { keys: keys(&["", "b", "missing", "b", "", "missing"]) }).await, Response::Integer(2));
        assert_eq!(side.run(Request::Exists { keys: keys(&["a", "b", ""]) }).await, Response::Integer(0));
        // A reserved key still refuses the whole command.
        side.run(Request::Set { key: "a".to_string(), value: "x".to_string() }).await;
        assert!(matches!(side.run(Request::Del { keys: keys(&["a", "a", "\0reserved"]) }).await, Response::Error(_)));
        assert_eq!(side.run(Request::Exists { keys: keys(&["a"]) }).await, Response::Integer(1));
    });
}

#[test]
fn nan_scores_are_refused_and_stored_ones_stay_readable() {
    block_on(async {
        let clock = Arc::new(ManualClock::new(0));
        let side = Side::open(&format1(), &clock);
        let zadd = |members: &[(f64, &str)]| Request::ZAdd {
            key: "z".to_string(),
            members: members.iter().map(|(score, member)| (*score, member.to_string())).collect(),
        };
        let not_a_float = error("ERR value is not a valid float");
        assert_eq!(side.run(zadd(&[(f64::NAN, "m")])).await, not_a_float);
        assert_eq!(side.run(zadd(&[(-f64::NAN, "m")])).await, not_a_float);
        // One NaN refuses the whole command: nothing is added.
        assert_eq!(side.run(zadd(&[(1.0, "a"), (f64::NAN, "m"), (2.0, "b")])).await, not_a_float);
        assert_eq!(side.run(Request::Type { key: "z".to_string() }).await, Response::String(Some("none".to_string())));
        // NaN is refused before the key is looked at.
        side.run(Request::Set { key: "text".to_string(), value: "x".to_string() }).await;
        for key in ["text", "\0reserved"] {
            let request = Request::ZAdd { key: key.to_string(), members: vec![(f64::NAN, "m".to_string())] };
            assert_eq!(side.run(request).await, not_a_float, "{:?}", key);
        }
        // Infinities are scores.
        assert_eq!(side.run(zadd(&[(f64::INFINITY, "top"), (f64::NEG_INFINITY, "bottom"), (0.0, "mid")])).await, Response::Integer(3));

        // A sorted set stored with a NaN score by an earlier version.
        let stored = DataType::SortedSet([("old".to_string(), f64::NAN), ("one".to_string(), 1.0)].into_iter().collect());
        side.executor.as_ref().unwrap().storage().set("legacy", stored).await.unwrap();
        let read = |request: Request| side.run(request);
        assert_eq!(
            read(Request::ZRange { key: "legacy".to_string(), start: 0, stop: -1, with_scores: true }).await,
            strings(&["one", "1", "old", "NaN"])
        );
        assert_eq!(
            read(Request::ZScore { key: "legacy".to_string(), member: "old".to_string() }).await,
            Response::String(Some("NaN".to_string()))
        );
        assert_eq!(read(Request::ZCard { key: "legacy".to_string() }).await, Response::Integer(2));
        // It can be given a real score, and removed.
        let fix = Request::ZAdd { key: "legacy".to_string(), members: vec![(2.0, "old".to_string())] };
        assert_eq!(side.run(fix).await, Response::Integer(0));
        assert_eq!(
            read(Request::ZRange { key: "legacy".to_string(), start: 0, stop: -1, with_scores: true }).await,
            strings(&["one", "1", "old", "2"])
        );
    });
}

// ---------------------------------------------------------------------------
// Tests: format 1 on disk
// ---------------------------------------------------------------------------

/// A format-1 string: its length as a little-endian `u64`, then its bytes.
fn v1_text(text: &str) -> Vec<u8> {
    let mut out = (text.len() as u64).to_le_bytes().to_vec();
    out.extend_from_slice(text.as_bytes());
    out
}

/// A format-1 value: the type tag as a little-endian `u32`, then the parts.
fn v1_value(tag: u32, parts: &[Vec<u8>]) -> Vec<u8> {
    let mut out = tag.to_le_bytes().to_vec();
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

fn v1_count(count: u64) -> Vec<u8> {
    count.to_le_bytes().to_vec()
}

/// The bytes format 1 writes, spelled out by hand from its layout, not
/// produced by the serializer under test. Any stage that changes what a
/// format-1 database holds on disk fails here.
#[test]
fn format1_writes_the_bytes_it_always_wrote() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    block_on(async {
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let executor = CommandExecutor::with_clock(open_format1_storage(&path), clock);
        let args = |line: &[&str]| Request::from_args(line.iter().map(|arg| arg.to_string()).collect()).unwrap();
        for line in [
            &["SET", "s", "hi"][..],
            &["SET", "", ""],
            &["INCR", "n"],
            &["RPUSH", "l", "a", "b"],
            &["LPUSH", "l", "c"],
            &["SADD", "st", "only"],
            &["HSET", "h", "name", "John"],
            &["ZADD", "z", "200", "bob", "100", "alice", "-0", "zero"],
            &["JSON.SET", "j", "$", " {\"b\": 1, \"a\": [true, null]} "],
            &["XADD", "x", "*", "f", "v"],
            // Leave nothing behind.
            &["SET", "gone", "x"],
            &["DEL", "gone"],
            &["RPUSH", "emptied", "x"],
            &["LPOP", "emptied"],
        ] {
            let reply = executor.execute(args(line)).await.unwrap();
            assert!(!matches!(reply, Response::Error(_)), "{:?}: {:?}", line, reply);
        }
    });

    let mut options = rocksdb::Options::default();
    options.create_if_missing(false);
    let db = rocksdb::DB::open(&options, &path).unwrap();
    let mut entries: Vec<(Vec<u8>, Vec<u8>)> = db
        .iterator(rocksdb::IteratorMode::Start)
        .map(|entry| entry.map(|(key, value)| (key.to_vec(), value.to_vec())).unwrap())
        .collect();

    // The stream entry holds the wall-clock time it was added at: 12 bytes
    // (seconds, nanoseconds) that no command returns. Blank them.
    let stream = entries.iter_mut().find(|(key, _)| key == b"x").expect("the stream is stored");
    let timestamp_at = 4 + 8 + v1_text("1700000000000-0").len();
    stream.1[timestamp_at..timestamp_at + 12].fill(0);

    let score = |score: f64| score.to_bits().to_le_bytes().to_vec();
    let mut marker = b"DKDB".to_vec();
    marker.extend_from_slice(&[1, 0, 0, 0, 1, 0, 0, 0]);
    let expected: Vec<(Vec<u8>, Vec<u8>)> = vec![
        // The empty key sorts before the reserved namespace.
        (b"".to_vec(), v1_value(0, &[v1_text("")])),
        (FORMAT_MARKER_KEY.to_vec(), marker),
        (b"h".to_vec(), v1_value(3, &[v1_count(1), v1_text("name"), v1_text("John")])),
        (b"j".to_vec(), v1_value(5, &[v1_text("{\"a\":[true,null],\"b\":1}")])),
        (b"l".to_vec(), v1_value(1, &[v1_count(3), v1_text("c"), v1_text("a"), v1_text("b")])),
        (b"n".to_vec(), v1_value(0, &[v1_text("1")])),
        (b"s".to_vec(), v1_value(0, &[v1_text("hi")])),
        (b"st".to_vec(), v1_value(2, &[v1_count(1), v1_text("only")])),
        (
            b"x".to_vec(),
            v1_value(6, &[v1_count(1), v1_text("1700000000000-0"), vec![0; 12], v1_count(1), v1_text("f"), v1_text("v")]),
        ),
        (
            b"z".to_vec(),
            // Members in byte order, each followed by its score.
            v1_value(
                4,
                // `ZADD` stores the score `-0` it was given as `0`.
                &[v1_count(3), v1_text("alice"), score(100.0), v1_text("bob"), score(200.0), v1_text("zero"), score(0.0)],
            ),
        ),
    ];
    assert_eq!(entries.len(), expected.len(), "{:02x?}", entries);
    for (found, expected) in entries.iter().zip(expected.iter()) {
        assert_eq!(found, expected, "key {:?}", String::from_utf8_lossy(&expected.0));
    }
    // The first example of the design document, byte for byte.
    assert_eq!(entries[6].1, [0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0x68, 0x69]);
}

/// A format-1 stream whose entries each have the one field `f`: the entry
/// count, then per entry its ID, 12 bytes of timestamp, and its fields.
fn v1_stream(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut parts = vec![v1_count(entries.len() as u64)];
    for (id, value) in entries {
        parts.extend([v1_text(id), vec![0; 12], v1_count(1), v1_text("f"), v1_text(value)]);
    }
    v1_value(6, &parts)
}

/// Before stream IDs were checked, `XADD` stored any text as an ID, in any
/// order. Such streams cannot be made through the command layer any more, so
/// their bytes are written here by hand. They must open, stay as they are on
/// disk until written to, and read by the rule documented on
/// `DataType::xrange` and `DataType::stream_last_id`.
#[test]
fn streams_stored_with_free_form_ids_stay_readable() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    drop(open_format1_storage(&path));

    let mixed = v1_stream(&[
        ("b-note", "1"),
        ("7-0", "2"),
        ("abc", "3"),
        ("3-5", "4"),
        ("5", "5"),
        ("3-5", "6"),
        ("007-1", "7"),
        // Format 1 read milliseconds as 128 bits. Beyond 64 it is not an ID.
        ("18446744073709551616-0", "8"),
        ("9-0", "9"),
    ]);
    let only_free_form = v1_stream(&[("x", "1"), ("", "2"), ("x", "3")]);
    let raw = |write: Option<(&[u8], &[u8])>, read: &[u8]| -> Option<Vec<u8>> {
        let mut options = rocksdb::Options::default();
        options.create_if_missing(false);
        let db = rocksdb::DB::open(&options, &path).unwrap();
        if let Some((key, value)) = write {
            db.put(key, value).unwrap();
        }
        db.get(read).unwrap()
    };
    raw(Some((b"mixed", &mixed)), b"mixed");
    raw(Some((b"free", &only_free_form)), b"free");

    let flat = |reply: Response| string_items(reply).unwrap_or_else(|reply| panic!("not an array of strings: {:?}", reply));
    // ID and value of each entry, in reply order.
    let entries = |reply: Response| -> Vec<(String, String)> {
        flat(reply).chunks(3).map(|entry| (entry[0].clone(), entry[2].clone())).collect()
    };
    let pairs = |expected: &[(&str, &str)]| -> Vec<(String, String)> {
        expected.iter().map(|(id, value)| (id.to_string(), value.to_string())).collect()
    };
    let id = |text: &str| Response::String(Some(text.to_string()));
    let xlen = |key: &str| Request::XLen { key: key.to_string() };
    let clock = Arc::new(ManualClock::new(1_000));

    block_on(async {
        let executor = CommandExecutor::with_clock(open_format1_storage(&path), clock.clone());
        let run = |request: Request| async { executor.execute(request).await.unwrap() };

        assert_eq!(run(Request::Type { key: "mixed".to_string() }).await, id("stream"));
        // Every entry counts.
        assert_eq!(run(xlen("mixed")).await, Response::Integer(9));
        assert_eq!(run(xlen("free")).await, Response::Integer(3));
        // `- +` returns everything: first the entries whose ID is not one,
        // in stored order, then the others in numeric order, with the text
        // they were stored with. Equal IDs keep their stored order.
        let everything = [
            ("b-note", "1"),
            ("abc", "3"),
            ("18446744073709551616-0", "8"),
            ("3-5", "4"),
            ("3-5", "6"),
            ("5", "5"),
            ("7-0", "2"),
            ("007-1", "7"),
            ("9-0", "9"),
        ];
        assert_eq!(entries(run(xrange_of("mixed", "-", "+")).await), pairs(&everything));
        let counted = Request::XRange { key: "mixed".to_string(), start: "-".to_string(), end: "+".to_string(), count: Some(4) };
        assert_eq!(entries(run(counted).await), pairs(&everything[..4]));
        assert_eq!(entries(run(xrange_of("free", "-", "+")).await), pairs(&[("x", "1"), ("", "2"), ("x", "3")]));
        // Any other bounds select by numeric ID, so only entries that have one.
        assert_eq!(entries(run(xrange_of("mixed", "0", "+")).await), pairs(&everything[3..]));
        assert_eq!(entries(run(xrange_of("mixed", "0-0", "18446744073709551615-18446744073709551615")).await), pairs(&everything[3..]));
        assert_eq!(entries(run(xrange_of("mixed", "-", "5")).await), pairs(&everything[3..6]));
        assert_eq!(entries(run(xrange_of("mixed", "7", "7")).await), pairs(&everything[6..8]));
        assert_eq!(entries(run(xrange_of("mixed", "3-5", "3-5")).await), pairs(&everything[3..5]));
        assert_eq!(run(xrange_of("free", "0", "+")).await, Response::Array(vec![]));
    });

    // Opening and reading rewrote nothing.
    assert_eq!(raw(None, b"mixed"), Some(mixed.clone()));
    assert_eq!(raw(None, b"free"), Some(only_free_form.clone()));

    block_on(async {
        let executor = CommandExecutor::with_clock(open_format1_storage(&path), clock.clone());
        let run = |request: Request| async { executor.execute(request).await.unwrap() };

        // The last ID is the greatest ID among the entries that have one:
        // 9-0, although it is not the entry stored last.
        for small in ["9-0", "8-7", "7-1", "3-5"] {
            assert_eq!(run(xadd_to("mixed", small)).await, error(ID_TOO_SMALL), "{}", small);
        }
        assert_eq!(run(xadd_to("mixed", "9-*")).await, id("9-1"));
        assert_eq!(run(xadd_to("mixed", "*")).await, id("1000-0"));
        assert_eq!(run(xlen("mixed")).await, Response::Integer(11));
        let reply = entries(run(xrange_of("mixed", "-", "+")).await);
        assert_eq!(reply[..3], pairs(&[("b-note", "1"), ("abc", "3"), ("18446744073709551616-0", "8")])[..]);
        assert_eq!(reply[8..], pairs(&[("9-0", "9"), ("9-1", "v"), ("1000-0", "v")])[..]);

        // With no entry that has an ID, the last ID is 0-0.
        assert_eq!(run(xadd_to("free", "0-0")).await, error(ID_ZERO));
        assert_eq!(run(xadd_to("free", "0-1")).await, id("0-1"));
        assert_eq!(run(xadd_to("free", "0-1")).await, error(ID_TOO_SMALL));
        assert_eq!(
            entries(run(xrange_of("free", "-", "+")).await),
            pairs(&[("x", "1"), ("", "2"), ("x", "3"), ("0-1", "v")])
        );
        assert_eq!(entries(run(xrange_of("free", "0", "+")).await), pairs(&[("0-1", "v")]));
    });

    // Still there after another close and reopen.
    block_on(async {
        let executor = CommandExecutor::with_clock(open_format1_storage(&path), clock.clone());
        assert_eq!(executor.execute(xlen("mixed")).await.unwrap(), Response::Integer(11));
        assert_eq!(executor.execute(xlen("free")).await.unwrap(), Response::Integer(4));
    });
}

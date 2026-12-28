//! Measurements behind `docs/storage-format-2-tuning.md`: storage format 1
//! against storage format 2, and format 2 under each of its index and read
//! settings ([`Format2Tuning`]). Not part of the default test run. Each
//! measurement is one `#[ignore]` test:
//!
//! ```bash
//! cargo test --offline --release --test v2_tuning_bench <name> -- --ignored --nocapture --test-threads=1
//! ```
//!
//! | Name | What it measures |
//! |---|---|
//! | `strings_by_setting` | `GET` and `SET` of small strings, in the memtable and in table files |
//! | `set_over_data_outside_the_block_cache` | `SET` with and without the header read on a database larger than its block cache |
//! | `collections_by_size` | every collection command at 10, 1,000 and 1,000,000 elements (`DISKDB_BENCH_SIZES` overrides the sizes) |
//! | `settings_on_a_mixed_database` | each setting on and off on a database of many collections of mixed sizes: reads, writes, size, memory |
//! | `settings_on_cold_collections` | each setting on collections that are not in the newer table files |
//! | `memtable_filter_size` | the size of the memtable's bloom filter against read and write time |
//! | `teardown_tombstones` | reads and writes while and after 100,000 per-element collections are created and deleted (`DISKDB_BENCH_CHURN` overrides the number) |
//! | `teardown_flush_limit` | the same at several values of the flush limit |
//! | `churn_inside_a_collection` | reads of one collection after many of its entries were replaced or removed |
//! | `churn_compaction` | the same with and without the background compaction of churned collections, at several limits: reads, the writes beside them, and what is written to table files |
//! | `inline_against_per_element` | both encodings of one collection at sizes from 8 to 2,048 entries |
//! | `threshold_sweep` | the nine threshold settings on one workload |
//! | `table_options_on_a_mixed_database` | size by kind of record; block size, restart interval and compression against size and read time |
//! | `whole_collection_scan` | where the time of a whole-collection read goes, and what `ReadOptions` change |
//! | `open_time` | the two-step open of a format-2 database |
//!
//! `DISKDB_BENCH_SCALE` (default 1) scales the mixed database.
//!
//! Commands go straight to `CommandExecutor::execute` as `Request` values:
//! no socket and no parsing. `SyncMode::No`. One task. Every database is in
//! a temporary directory under the system's and is removed at the end.
//! The heavy ones (1,000,000 elements, 100,000 collections) need a few
//! gigabytes of free memory and disk; run them one at a time.

use diskdb::commands::CommandExecutor;
use diskdb::config::SyncMode;
use diskdb::data_types::{DataType, StreamEntry};
use diskdb::protocol::{Request, Response};
use diskdb::storage::rocksdb_storage::{format2_database_options, Format2Tuning, RocksDBStorage, StorageOptions};
use diskdb::storage::v2::elements::{PartScan, SeekMode};
use diskdb::storage::v2::keys::{self, KeyClass};
use diskdb::storage::Storage;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, UNIX_EPOCH};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Common
// ---------------------------------------------------------------------------

const NONE: Format2Tuning = Format2Tuning::NONE;

/// What is measured: a storage format and, for format 2, its settings and
/// thresholds.
#[derive(Clone, Copy)]
struct Setup {
    name: &'static str,
    format: u32,
    tuning: Format2Tuning,
    entries: usize,
    bytes: usize,
    cache_bytes: usize,
}

impl Setup {
    const fn format1() -> Setup {
        Setup { name: "format 1", format: 1, tuning: NONE, entries: 128, bytes: 4096, cache_bytes: 64 << 20 }
    }

    const fn format2(name: &'static str, tuning: Format2Tuning) -> Setup {
        Setup { name, format: 2, tuning, entries: 128, bytes: 4096, cache_bytes: 64 << 20 }
    }

    fn options(&self) -> StorageOptions {
        StorageOptions {
            new_database_format: self.format,
            sync_mode: SyncMode::No,
            inline_max_entries: self.entries,
            inline_max_bytes: self.bytes,
            block_cache_bytes: self.cache_bytes,
            format2: self.tuning,
            ..StorageOptions::default()
        }
    }
}

struct Bench {
    storage: Arc<RocksDBStorage>,
    executor: CommandExecutor,
    path: PathBuf,
    setup: Setup,
    _dir: TempDir,
}

fn open(setup: Setup) -> Bench {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let storage = Arc::new(RocksDBStorage::with_options(&path, &setup.options()).unwrap());
    assert_eq!(storage.format().format_version, setup.format);
    let executor = CommandExecutor::new(storage.clone());
    Bench { storage, executor, path, setup, _dir: dir }
}

impl Bench {
    /// Close and open again, with the same settings.
    fn reopen(self) -> Bench {
        let Bench { storage, executor, path, setup, _dir } = self;
        drop(executor);
        drop(storage);
        let storage = Arc::new(RocksDBStorage::with_options(&path, &setup.options()).unwrap());
        let executor = CommandExecutor::new(storage.clone());
        Bench { storage, executor, path, setup, _dir }
    }

    async fn run(&self, request: Request) -> Response {
        self.executor.execute(request).await.unwrap()
    }

    /// Nanoseconds one command took.
    async fn timed(&self, request: Request) -> u64 {
        let start = Instant::now();
        let reply = self.executor.execute(request).await.unwrap();
        let nanos = start.elapsed().as_nanos() as u64;
        std::hint::black_box(reply);
        nanos
    }

    async fn flush(&self) {
        self.storage.flush().await.unwrap();
    }

    fn table_bytes(&self) -> u64 {
        table_bytes(&self.path)
    }
}

/// Bytes of table files in a database directory.
fn table_bytes(path: &Path) -> u64 {
    let mut tables = 0;
    for entry in std::fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        if entry.path().extension().is_some_and(|extension| extension == "sst") {
            tables += entry.metadata().unwrap().len();
        }
    }
    tables
}

fn table_files(path: &Path) -> usize {
    std::fs::read_dir(path)
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().path().extension().is_some_and(|extension| extension == "sst"))
        .count()
}

/// A deterministic generator.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Samples of one measurement, in nanoseconds.
#[derive(Default, Clone)]
struct Samples(Vec<u64>);

impl Samples {
    fn add(&mut self, nanos: u64) {
        self.0.push(nanos);
    }

    fn sorted(&self) -> Vec<u64> {
        let mut sorted = self.0.clone();
        sorted.sort_unstable();
        sorted
    }

    fn quantile(&self, q: f64) -> f64 {
        let sorted = self.sorted();
        if sorted.is_empty() {
            return f64::NAN;
        }
        sorted[((sorted.len() - 1) as f64 * q).round() as usize] as f64
    }

    fn median(&self) -> f64 {
        self.quantile(0.5)
    }

    /// "median (p99)" in microseconds.
    fn cell(&self) -> String {
        if self.0.is_empty() {
            return "-".to_string();
        }
        format!("{} ({})", micros(self.median()), micros(self.quantile(0.99)))
    }
}

fn micros(nanos: f64) -> String {
    let micros = nanos / 1000.0;
    if micros >= 100.0 {
        format!("{:.0}", micros)
    } else if micros >= 10.0 {
        format!("{:.1}", micros)
    } else {
        format!("{:.2}", micros)
    }
}

/// Median, least and greatest of a few numbers (one per run).
fn spread(values: &[f64]) -> (f64, f64, f64) {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (sorted[sorted.len() / 2], sorted[0], sorted[sorted.len() - 1])
}

fn spread_cell(values: &[f64]) -> String {
    let (median, least, greatest) = spread(values);
    format!("{:.0} ({:.0}..{:.0})", median, least, greatest)
}

fn row(cells: &[String]) {
    println!("| {} |", cells.join(" | "));
}

fn header(cells: &[&str]) {
    println!();
    println!("| {} |", cells.join(" | "));
    println!("|{}|", cells.iter().map(|_| "---").collect::<Vec<_>>().join("|"));
}

fn s(text: impl Into<String>) -> String {
    text.into()
}

/// Free memory and disk, printed before a heavy measurement.
fn report_resources(what: &str) {
    let run = |program: &str, args: &[&str]| -> String {
        std::process::Command::new(program)
            .args(args)
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).to_string())
            .unwrap_or_default()
    };
    let memory = run("memory_pressure", &[]);
    let memory = memory.lines().last().unwrap_or("").trim().to_string();
    let disk = run("df", &["-k", std::env::temp_dir().to_str().unwrap()]);
    let disk = disk.lines().last().unwrap_or("").split_whitespace().nth(3).unwrap_or("?").to_string();
    println!("resources before {}: {}; {} KiB free in the temporary directory", what, memory, disk);
}

fn settings() -> Vec<Setup> {
    vec![
        Setup::format2("no settings", NONE),
        Setup::format2("prefix extractor, total-order scans", Format2Tuning { prefix_extractor: true, ..NONE }),
        Setup::format2("prefix extractor, prefix scans", Format2Tuning { prefix_extractor: true, prefix_seek: true, ..NONE }),
        Setup::format2(
            "+ memtable prefix bloom",
            Format2Tuning { prefix_extractor: true, prefix_seek: true, memtable_prefix_bloom: true, ..NONE },
        ),
        Setup::format2("memtable whole-key filter only", Format2Tuning { memtable_whole_key_filter: true, ..NONE }),
        Setup::format2("data-block hash index only", Format2Tuning { data_block_hash_index: true, ..NONE }),
        Setup::format2("blind SET only", Format2Tuning { blind_set: true, ..NONE }),
        Setup::format2(
            "everything on",
            Format2Tuning {
                prefix_extractor: true,
                prefix_seek: true,
                memtable_prefix_bloom: true,
                memtable_whole_key_filter: true,
                data_block_hash_index: true,
                blind_set: true,
                teardown_flush_limit: 2000,
                churn_compaction_limit: 2000,
                churn_compaction_rest: 19,
            },
        ),
        Setup::format2("defaults", Format2Tuning::default()),
    ]
}

// ---------------------------------------------------------------------------
// Strings
// ---------------------------------------------------------------------------

const PRELOADED: usize = 200_000;
const STRING_COMMANDS: usize = 40_000;

fn string_key(i: usize) -> String {
    format!("user:{:08}", i)
}

/// One run on a fresh database: 200,000 strings loaded, flushed and
/// compacted, then each workload in turn. Nanoseconds per command.
async fn string_run(setup: Setup, run: usize) -> Vec<f64> {
    let bench = open(setup);
    for i in 0..PRELOADED {
        bench.run(Request::Set { key: string_key(i), value: format!("value-{:08}", i) }).await;
    }
    bench.flush().await;
    bench.storage.compact();
    let mut rng = Lcg(run as u64 + 1);
    let mut results = Vec::new();
    let mut time = |nanos: u128| results.push(nanos as f64 / STRING_COMMANDS as f64);

    // GET of keys that are in the table file, and of keys that are nowhere.
    let start = Instant::now();
    for _ in 0..STRING_COMMANDS {
        bench.run(Request::Get { key: string_key(rng.below(PRELOADED)) }).await;
    }
    time(start.elapsed().as_nanos());
    let start = Instant::now();
    for _ in 0..STRING_COMMANDS {
        bench.run(Request::Get { key: format!("nobody:{:08}", rng.below(PRELOADED)) }).await;
    }
    time(start.elapsed().as_nanos());

    // SET of keys that exist in the table file (the old header is there to
    // be read), then of new keys, then again over 1,000 keys that are now
    // in the memtable.
    let start = Instant::now();
    for i in 0..STRING_COMMANDS {
        bench.run(Request::Set { key: string_key(rng.below(PRELOADED)), value: format!("fresh-{:08}", i) }).await;
    }
    time(start.elapsed().as_nanos());
    let start = Instant::now();
    for i in 0..STRING_COMMANDS {
        bench.run(Request::Set { key: format!("new:{:08}", i), value: format!("value-{:08}", i) }).await;
    }
    time(start.elapsed().as_nanos());
    let start = Instant::now();
    for i in 0..STRING_COMMANDS {
        bench.run(Request::Set { key: format!("new:{:08}", i % 1000), value: format!("again-{:08}", i) }).await;
    }
    time(start.elapsed().as_nanos());

    // GET with a memtable of 80,000 entries above the table file: keys in
    // the memtable, keys in the file, keys nowhere.
    let start = Instant::now();
    for _ in 0..STRING_COMMANDS {
        bench.run(Request::Get { key: format!("new:{:08}", rng.below(STRING_COMMANDS)) }).await;
    }
    time(start.elapsed().as_nanos());
    let start = Instant::now();
    for _ in 0..STRING_COMMANDS {
        bench.run(Request::Get { key: string_key(rng.below(PRELOADED)) }).await;
    }
    time(start.elapsed().as_nanos());
    let start = Instant::now();
    for _ in 0..STRING_COMMANDS {
        bench.run(Request::Get { key: format!("nobody:{:08}", rng.below(PRELOADED)) }).await;
    }
    time(start.elapsed().as_nanos());
    results
}

const STRING_WORKLOADS: [&str; 8] = [
    "GET hit, table file",
    "GET miss, table file",
    "SET over a key in the table file",
    "SET new key",
    "SET over a key in the memtable",
    "GET hit, memtable",
    "GET hit, table file under a memtable",
    "GET miss under a memtable",
];

#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn strings_by_setting() {
    const RUNS: usize = 7;
    let mut setups = vec![Setup::format1()];
    setups.extend(settings());
    let mut results: Vec<Vec<Vec<f64>>> = vec![vec![Vec::new(); STRING_WORKLOADS.len()]; setups.len()];
    for run in 0..RUNS {
        // Alternate the order between runs.
        let mut order: Vec<usize> = (0..setups.len()).collect();
        if run % 2 == 1 {
            order.reverse();
        }
        for index in order {
            let run_results = string_run(setups[index], run).await;
            for (workload, nanos) in run_results.into_iter().enumerate() {
                results[index][workload].push(nanos);
            }
        }
    }
    println!("nanoseconds per command, median of {} runs (least..greatest); {} commands per run and workload", RUNS, STRING_COMMANDS);
    println!("each run: a new database, {} strings loaded, flushed and compacted, then the workloads in this order", PRELOADED);
    let mut titles = vec!["workload"];
    titles.extend(setups.iter().map(|setup| setup.name));
    header(&titles);
    for (workload, name) in STRING_WORKLOADS.iter().enumerate() {
        let mut cells = vec![s(*name)];
        for index in 0..setups.len() {
            cells.push(spread_cell(&results[index][workload]));
        }
        row(&cells);
    }
}

/// A value that does not compress, so that the size on disk is what it
/// looks like.
fn noise(rng: &mut Lcg, len: usize) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_";
    (0..len).map(|_| ALPHABET[rng.below(64)] as char).collect()
}

#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn set_over_data_outside_the_block_cache() {
    const KEYS: usize = 2_000_000;
    const COMMANDS: usize = 20_000;
    const RUNS: usize = 5;
    report_resources("set_over_data_outside_the_block_cache");
    let small_cache = 8 << 20;
    let setups = [
        Setup { cache_bytes: small_cache, ..Setup::format1() },
        Setup { cache_bytes: small_cache, ..Setup::format2("format 2, SET reads the header", NONE) },
        Setup { cache_bytes: small_cache, ..Setup::format2("format 2, blind SET", Format2Tuning { blind_set: true, ..NONE }) },
        Setup { cache_bytes: small_cache, ..Setup::format2("format 2, defaults", Format2Tuning::default()) },
    ];
    let mut benches = Vec::new();
    for setup in setups {
        let bench = open(setup);
        let mut rng = Lcg(7);
        for i in 0..KEYS {
            bench.run(Request::Set { key: string_key(i), value: noise(&mut rng, 100) }).await;
        }
        bench.flush().await;
        bench.storage.compact();
        println!("{}: {} keys, {} MiB of table files, block cache {} MiB", setup.name, KEYS, bench.table_bytes() >> 20, small_cache >> 20);
        benches.push(bench);
    }
    let mut set: Vec<Vec<f64>> = vec![Vec::new(); benches.len()];
    let mut get: Vec<Vec<f64>> = vec![Vec::new(); benches.len()];
    let mut blind = vec![0u64; benches.len()];
    for run in 0..RUNS {
        let mut order: Vec<usize> = (0..benches.len()).collect();
        if run % 2 == 1 {
            order.reverse();
        }
        for index in order {
            let bench = &benches[index];
            let mut rng = Lcg(100 + run as u64);
            let before = bench.storage.format2_counters().map(|counters| counters.blind_sets).unwrap_or(0);
            let start = Instant::now();
            for _ in 0..COMMANDS {
                bench.run(Request::Set { key: string_key(rng.below(KEYS)), value: noise(&mut rng, 100) }).await;
            }
            set[index].push(start.elapsed().as_nanos() as f64 / COMMANDS as f64);
            blind[index] += bench.storage.format2_counters().map(|counters| counters.blind_sets).unwrap_or(0) - before;
            let start = Instant::now();
            for _ in 0..COMMANDS {
                bench.run(Request::Get { key: string_key(rng.below(KEYS)) }).await;
            }
            get[index].push(start.elapsed().as_nanos() as f64 / COMMANDS as f64);
        }
    }
    println!("nanoseconds per command, median of {} runs (least..greatest), {} commands a run, keys uniformly at random", RUNS, COMMANDS);
    println!("the table files are in the operating system's page cache; a block-cache miss is a read from there, a checksum and an LZ4 decompression, not a disk seek");
    header(&["setup", "SET over an existing key", "GET (for scale)", "SETs that were blind"]);
    for (index, bench) in benches.iter().enumerate() {
        row(&[s(bench.setup.name), spread_cell(&set[index]), spread_cell(&get[index]), format!("{} of {}", blind[index], RUNS * COMMANDS)]);
    }
}

// ---------------------------------------------------------------------------
// One collection by size
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Hash,
    Set,
    List,
    Zset,
    Stream,
}

const KINDS: [Kind; 5] = [Kind::Hash, Kind::Set, Kind::List, Kind::Zset, Kind::Stream];

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Hash => "hash",
            Kind::Set => "set",
            Kind::List => "list",
            Kind::Zset => "sorted set",
            Kind::Stream => "stream",
        }
    }
}

fn element(i: usize) -> String {
    format!("member-{:08}", i)
}

fn score_of(i: usize, size: usize) -> f64 {
    ((i as u64 * 7919) % size.max(1) as u64) as f64
}

/// Eight hexadecimal digits that differ from one collection to the next,
/// for the entries of collection `i`: without them every collection of a
/// database would hold the same bytes, and a block of them would compress
/// to nearly nothing.
fn tag(i: usize) -> String {
    format!("-{:08x}", (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32)
}

/// A collection of `size` entries as a whole value. `pad` is added to
/// every entry (hash values, set and sorted-set members, list items, the
/// stream field's value) to make it larger.
fn whole(kind: Kind, size: usize, pad: &str) -> DataType {
    match kind {
        Kind::Hash => DataType::Hash((0..size).map(|i| (element(i), format!("value-{:08}{}", i, pad))).collect::<HashMap<_, _>>()),
        Kind::Set => DataType::Set((0..size).map(|i| format!("{}{}", element(i), pad)).collect::<HashSet<_>>()),
        Kind::List => DataType::List((0..size).map(|i| format!("{}{}", element(i), pad)).collect()),
        Kind::Zset => DataType::SortedSet(
            (0..size).map(|i| (format!("{}{}", element(i), pad), score_of(i, size))).collect::<BTreeMap<_, _>>(),
        ),
        Kind::Stream => DataType::Stream(
            (0..size)
                .map(|i| StreamEntry {
                    id: format!("{}-0", i + 1),
                    timestamp: UNIX_EPOCH,
                    fields: vec![(s("f"), format!("value-{:08}{}", i, pad))],
                })
                .collect(),
        ),
    }
}

/// An operation on the collection at key `c` of `size` entries: the timed
/// request for sample `i`, and a request that undoes it (not timed).
type Operation = (&'static str, fn(usize, usize) -> Request, Option<fn(usize, usize) -> Request>);

fn key() -> String {
    s("c")
}

/// An index spread over the collection, different for every sample.
fn spread_index(i: usize, size: usize) -> usize {
    (i.wrapping_mul(7919).wrapping_add(13)) % size
}

fn operations(kind: Kind) -> Vec<Operation> {
    match kind {
        Kind::Hash => vec![
            (
                "HSET new field",
                |i, _| Request::HSet { key: key(), field: format!("new-{:08}", i), value: s("value") },
                Some(|i, _| Request::HDel { key: key(), fields: vec![format!("new-{:08}", i)] }),
            ),
            ("HGET hit", |i, size| Request::HGet { key: key(), field: element(spread_index(i, size)) }, None),
            ("HGET miss", |i, _| Request::HGet { key: key(), field: format!("absent-{:08}", i) }, None),
            ("HGETALL", |_, _| Request::HGetAll { key: key() }, None),
        ],
        Kind::Set => vec![
            (
                "SADD new member",
                |i, _| Request::SAdd { key: key(), members: vec![format!("new-{:08}", i)] },
                Some(|i, _| Request::SRem { key: key(), members: vec![format!("new-{:08}", i)] }),
            ),
            ("SISMEMBER hit", |i, size| Request::SIsMember { key: key(), member: element(spread_index(i, size)) }, None),
            ("SMEMBERS", |_, _| Request::SMembers { key: key() }, None),
        ],
        Kind::List => vec![
            (
                "RPUSH one",
                |i, _| Request::RPush { key: key(), values: vec![format!("new-{:08}", i)] },
                Some(|_, _| Request::RPop { key: key(), count: None }),
            ),
            ("LRANGE head 10", |_, _| Request::LRange { key: key(), start: 0, stop: 9 }, None),
            (
                "LRANGE middle 10",
                |_, size| Request::LRange { key: key(), start: (size / 2) as i64, stop: (size / 2 + 9) as i64 },
                None,
            ),
            ("LRANGE tail 10", |_, _| Request::LRange { key: key(), start: -10, stop: -1 }, None),
            ("LRANGE 0 -1", |_, _| Request::LRange { key: key(), start: 0, stop: -1 }, None),
        ],
        Kind::Zset => vec![
            (
                "ZADD new member",
                |i, _| Request::ZAdd { key: key(), members: vec![(i as f64 + 0.5, format!("new-{:08}", i))] },
                Some(|i, _| Request::ZRem { key: key(), members: vec![format!("new-{:08}", i)] }),
            ),
            ("ZSCORE hit", |i, size| Request::ZScore { key: key(), member: element(spread_index(i, size)) }, None),
            ("ZRANGE head 10", |_, _| Request::ZRange { key: key(), start: 0, stop: 9, with_scores: false }, None),
            (
                "ZRANGE middle 10",
                |_, size| Request::ZRange {
                    key: key(),
                    start: (size / 2) as i64,
                    stop: (size / 2 + 9) as i64,
                    with_scores: false,
                },
                None,
            ),
            ("ZRANGE tail 10", |_, _| Request::ZRange { key: key(), start: -10, stop: -1, with_scores: false }, None),
            ("ZRANGE 0 -1", |_, _| Request::ZRange { key: key(), start: 0, stop: -1, with_scores: false }, None),
        ],
        Kind::Stream => vec![
            ("XADD *", |_, _| Request::XAdd { key: key(), id: s("*"), fields: vec![(s("f"), s("value"))] }, None),
            (
                "XRANGE middle 10",
                |_, size| Request::XRange { key: key(), start: format!("{}", size / 2 + 1), end: s("+"), count: Some(10) },
                None,
            ),
            ("XRANGE - +", |_, _| Request::XRange { key: key(), start: s("-"), end: s("+"), count: None }, None),
        ],
    }
}

fn sizes_from_env(default: &[usize]) -> Vec<usize> {
    match std::env::var("DISKDB_BENCH_SIZES") {
        Ok(text) if !text.trim().is_empty() => text.split(',').map(|size| size.trim().parse().unwrap()).collect(),
        _ => default.to_vec(),
    }
}

/// How many samples of an operation fit a time budget, from the time of
/// one.
fn sample_count(one: u64, budget_ms: u64, most: usize) -> usize {
    ((budget_ms * 1_000_000 / one.max(1)) as usize).clamp(5, most)
}

#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn collections_by_size() {
    const ROUNDS: usize = 3;
    let sizes = sizes_from_env(&[10, 1_000, 1_000_000]);
    // `DISKDB_BENCH_SETTINGS=all` measures every setting of `settings()`
    // instead, and `DISKDB_BENCH_KINDS=hash,zset` only those types.
    let setups = if std::env::var("DISKDB_BENCH_SETTINGS").as_deref() == Ok("all") {
        settings()
    } else {
        vec![Setup::format1(), Setup::format2("format 2, no settings", NONE), Setup::format2("format 2, defaults", Format2Tuning::default())]
    };
    let only = std::env::var("DISKDB_BENCH_KINDS").unwrap_or_default();
    println!("one collection of the size given in a database of its own, stored whole and flushed");
    println!("each cell: median (99th percentile) microseconds per command, and the number of samples, over {} rounds;", ROUNDS);
    println!("the setups alternate which goes first; an addition is followed by its removal, which is not timed");
    for kind in KINDS {
        if !only.is_empty() && !only.split(',').any(|name| name.trim() == kind.name()) {
            continue;
        }
        let operations = operations(kind);
        let mut titles = vec!["entries", "setup"];
        titles.extend(operations.iter().map(|(name, _, _)| *name));
        titles.push("flushed bytes");
        titles.push("table files per level as flushed");
        titles.push("bytes after a full compaction");
        let mut lines = Vec::new();
        for &size in &sizes {
            if size >= 1_000_000 {
                report_resources(&format!("{} of {}", kind.name(), size));
            }
            let mut benches = Vec::new();
            for setup in setups.iter().copied() {
                let bench = open(setup);
                bench.storage.set("c", whole(kind, size, "")).await.unwrap();
                bench.flush().await;
                benches.push(bench);
            }
            let mut cells: Vec<Vec<Samples>> = vec![vec![Samples::default(); operations.len()]; setups.len()];
            let mut serial = 0usize;
            // All the reads first, on the collection as flushed: the writes
            // leave deletion markers that later scans step over (measured
            // on its own in `teardown_tombstones`).
            for writes in [false, true] {
                for round in 0..=ROUNDS {
                    let mut order: Vec<usize> = (0..setups.len()).collect();
                    if round % 2 == 1 {
                        order.reverse();
                    }
                    for index in order {
                        let bench = &benches[index];
                        for (op, (name, make, undo)) in operations.iter().enumerate() {
                            let is_write = undo.is_some() || *name == "XADD *";
                            if is_write != writes {
                                continue;
                            }
                            let one = bench.timed(make(serial, size)).await;
                            if let Some(undo) = undo {
                                bench.run(undo(serial, size)).await;
                            }
                            serial += 1;
                            let mut count = sample_count(one, 400, 2000);
                            if *name == "XADD *" {
                                // Not undone: keep the stream near its size
                                // (and, at 10 entries, inline).
                                count = count.min((size / 4).clamp(5, 50));
                            }
                            // Round 0 is a warm-up.
                            for _ in 0..count {
                                let nanos = bench.timed(make(serial, size)).await;
                                if round > 0 {
                                    cells[index][op].add(nanos);
                                }
                                if let Some(undo) = undo {
                                    bench.run(undo(serial, size)).await;
                                }
                                serial += 1;
                            }
                            if *name == "XADD *" {
                                bench.storage.set("c", whole(kind, size, "")).await.unwrap();
                            }
                        }
                    }
                }
            }
            for (index, bench) in benches.iter().enumerate() {
                // The size as first flushed is what the table reports; the
                // writes above added tombstones and new files.
                let fresh = open(bench.setup);
                fresh.storage.set("c", whole(kind, size, "")).await.unwrap();
                fresh.flush().await;
                let mut line = vec![format!("{}", size), s(bench.setup.name)];
                for samples in &cells[index] {
                    line.push(format!("{}, n={}", samples.cell(), samples.0.len()));
                }
                line.push(format!("{}", fresh.table_bytes()));
                settle(&fresh);
                line.push(levels(&fresh));
                fresh.storage.compact();
                line.push(format!("{}", fresh.table_bytes()));
                lines.push(line);
            }
        }
        println!();
        println!("{}", kind.name());
        header(&titles);
        for line in lines {
            row(&line);
        }
    }
}

// ---------------------------------------------------------------------------
// A database of many collections of mixed sizes
// ---------------------------------------------------------------------------

fn scale() -> f64 {
    std::env::var("DISKDB_BENCH_SCALE").ok().and_then(|text| text.parse().ok()).unwrap_or(1.0)
}

#[derive(Clone)]
struct Collection {
    kind: Kind,
    key: String,
    size: usize,
}

/// Per type: 2,000 collections of 2 to 20 entries (inline), 600 of 130 to
/// 500, 30 of 5,000 and 2 of 100,000 (per element); times the scale.
fn mixed_collections(scale: f64) -> Vec<Collection> {
    let mut rng = Lcg(42);
    let mut all = Vec::new();
    let count = |n: f64| ((n * scale).ceil() as usize).max(1);
    for kind in KINDS {
        for i in 0..count(2000.0) {
            all.push(Collection { kind, key: format!("{}:small:{:05}", kind.name(), i), size: 2 + rng.below(19) });
        }
        for i in 0..count(600.0) {
            all.push(Collection { kind, key: format!("{}:medium:{:05}", kind.name(), i), size: 130 + rng.below(371) });
        }
        for i in 0..count(30.0) {
            all.push(Collection { kind, key: format!("{}:large:{:05}", kind.name(), i), size: 5000 });
        }
        for i in 0..count(2.0) {
            let size = (100_000.0 * scale.min(1.0)) as usize;
            all.push(Collection { kind, key: format!("{}:huge:{:05}", kind.name(), i), size: size.max(5000) });
        }
    }
    // A fixed shuffle, so that the types and sizes are mixed in the files.
    for i in (1..all.len()).rev() {
        let j = rng.below(i + 1);
        all.swap(i, j);
    }
    all
}

const VALUE_PADS: [&str; 5] = ["", "-padding", "-padding-padding-", "-padding-padding-padding", "-p"];

fn mixed_value(i: usize) -> String {
    format!("value-{:08}{}", i, VALUE_PADS[i % 5])
}

/// Add the elements `from..to` of a collection.
async fn add_elements(bench: &Bench, collection: &Collection, from: usize, to: usize) {
    let key = || collection.key.clone();
    match collection.kind {
        Kind::Hash => {
            for i in from..to {
                bench.run(Request::HSet { key: key(), field: element(i), value: mixed_value(i) }).await;
            }
        }
        Kind::Stream => {
            for i in from..to {
                let fields = vec![(s("f"), mixed_value(i))];
                bench.run(Request::XAdd { key: key(), id: format!("{}-0", i + 1), fields }).await;
            }
        }
        kind => {
            let mut start = from;
            while start < to {
                let end = (start + 50).min(to);
                let request = match kind {
                    Kind::Set => Request::SAdd { key: key(), members: (start..end).map(element).collect() },
                    Kind::List => Request::RPush { key: key(), values: (start..end).map(element).collect() },
                    _ => Request::ZAdd {
                        key: key(),
                        members: (start..end).map(|i| (score_of(i, collection.size), element(i))).collect(),
                    },
                };
                bench.run(request).await;
                start = end;
            }
        }
    }
}

fn mixed_strings(scale: f64) -> usize {
    ((200_000.0 * scale) as usize).max(1000)
}

const PASSES: usize = 10;
/// The passes after which the whole database is compacted. Level 0 never
/// holds more than three files, so RocksDB starts no compaction of its own.
const COMPACT_AFTER: [usize; 3] = [2, 5, 7];

/// The first `upto` entries of a mixed collection as a whole value: what
/// `add_elements` builds with commands.
fn whole_mixed(collection: &Collection, upto: usize) -> DataType {
    match collection.kind {
        Kind::Hash => DataType::Hash((0..upto).map(|i| (element(i), mixed_value(i))).collect::<HashMap<_, _>>()),
        Kind::Set => DataType::Set((0..upto).map(element).collect::<HashSet<_>>()),
        Kind::List => DataType::List((0..upto).map(element).collect()),
        Kind::Zset => DataType::SortedSet((0..upto).map(|i| (element(i), score_of(i, collection.size))).collect::<BTreeMap<_, _>>()),
        Kind::Stream => DataType::Stream(
            (0..upto)
                .map(|i| StreamEntry {
                    id: format!("{}-0", i + 1),
                    timestamp: UNIX_EPOCH,
                    fields: vec![(s("f"), mixed_value(i))],
                })
                .collect(),
        ),
    }
}

/// Build the mixed database in ten passes, each adding a tenth of every
/// collection and of the strings and ending in a flush; a full compaction
/// after the third, sixth and eighth. It ends as one compacted level
/// holding four fifths of the data and two newer files above it, with
/// every large collection spread over all three; the same shape under
/// every setup (the size table prints the files per level).
///
/// Format 1 stores each collection whole at every pass instead of growing
/// it entry by entry, which would take hours at these sizes; the content
/// is the same.
async fn build_mixed(bench: &Bench, collections: &[Collection], strings: usize) {
    let mut rng = Lcg(9);
    for pass in 0..PASSES {
        for i in (strings * pass / PASSES)..(strings * (pass + 1) / PASSES) {
            let len = 20 + i % 180;
            bench.run(Request::Set { key: string_key(i), value: noise(&mut rng, len) }).await;
        }
        for collection in collections {
            let (from, to) = (collection.size * pass / PASSES, collection.size * (pass + 1) / PASSES);
            if bench.setup.format == 1 {
                bench.storage.set(&collection.key, whole_mixed(collection, to)).await.unwrap();
            } else {
                add_elements(bench, collection, from, to).await;
            }
        }
        bench.flush().await;
        if COMPACT_AFTER.contains(&pass) {
            bench.storage.compact();
        }
    }
    settle(bench);
}

/// Wait until RocksDB has no flush or compaction running or due.
fn settle(bench: &Bench) {
    const BUSY: [&str; 4] = [
        "rocksdb.mem-table-flush-pending",
        "rocksdb.num-running-flushes",
        "rocksdb.compaction-pending",
        "rocksdb.num-running-compactions",
    ];
    let mut quiet = 0;
    while quiet < 3 {
        let busy = BUSY.iter().any(|name| bench.storage.rocksdb_property(name).unwrap_or(0) > 0);
        quiet = if busy { 0 } else { quiet + 1 };
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Table files per level, as "n0/n1/n2/...".
fn levels(bench: &Bench) -> String {
    (0..7)
        .map(|level| bench.storage.rocksdb_property(&format!("rocksdb.num-files-at-level{}", level)).unwrap_or(0).to_string())
        .collect::<Vec<_>>()
        .join("/")
}

struct Workload {
    name: &'static str,
    samples: usize,
    make: Box<dyn Fn(&mut Lcg) -> Request>,
}

fn undo_of(request: &Request) -> Option<Request> {
    match request {
        Request::HSet { key, field, .. } => Some(Request::HDel { key: key.clone(), fields: vec![field.clone()] }),
        Request::SAdd { key, members } => Some(Request::SRem { key: key.clone(), members: members.clone() }),
        Request::ZAdd { key, members } => {
            Some(Request::ZRem { key: key.clone(), members: members.iter().map(|(_, member)| member.clone()).collect() })
        }
        Request::RPush { key, .. } => Some(Request::RPop { key: key.clone(), count: None }),
        _ => None,
    }
}

fn of_kind(collections: &[Collection], kind: Kind, least: usize, most: usize) -> Arc<Vec<Collection>> {
    Arc::new(
        collections
            .iter()
            .filter(|collection| collection.kind == kind && collection.size >= least && collection.size <= most)
            .cloned()
            .collect(),
    )
}

fn read_workloads(collections: &[Collection], strings: usize) -> Vec<Workload> {
    let per_element = |kind| of_kind(collections, kind, 130, usize::MAX);
    let medium = |kind| of_kind(collections, kind, 130, 500);
    let large = |kind| of_kind(collections, kind, 5000, 5000);
    let pick = |rng: &mut Lcg, from: &Arc<Vec<Collection>>| -> Collection { from[rng.below(from.len())].clone() };
    let mut workloads: Vec<Workload> = Vec::new();
    let mut add = |name: &'static str, samples: usize, make: Box<dyn Fn(&mut Lcg) -> Request>| {
        workloads.push(Workload { name, samples, make })
    };
    add("GET hit", 5000, Box::new(move |rng| Request::Get { key: string_key(rng.below(strings)) }));
    add("GET miss", 5000, Box::new(move |rng| Request::Get { key: format!("nobody:{:08}", rng.below(strings)) }));
    let hashes = per_element(Kind::Hash);
    let from = hashes.clone();
    add(
        "HGET hit",
        5000,
        Box::new(move |rng| {
            let c = pick(rng, &from);
            Request::HGet { key: c.key, field: element(rng.below(c.size)) }
        }),
    );
    let from = hashes.clone();
    add(
        "HGET miss, field",
        5000,
        Box::new(move |rng| {
            let c = pick(rng, &from);
            Request::HGet { key: c.key, field: format!("absent-{:08}", rng.below(c.size)) }
        }),
    );
    add("HGET miss, key", 5000, Box::new(move |rng| Request::HGet { key: format!("nohash:{:06}", rng.below(100_000)), field: s("f") }));
    let from = per_element(Kind::Set);
    add(
        "SISMEMBER hit",
        5000,
        Box::new(move |rng| {
            let c = pick(rng, &from);
            Request::SIsMember { key: c.key, member: element(rng.below(c.size)) }
        }),
    );
    let from = per_element(Kind::Zset);
    add(
        "ZSCORE hit",
        5000,
        Box::new(move |rng| {
            let c = pick(rng, &from);
            Request::ZScore { key: c.key, member: element(rng.below(c.size)) }
        }),
    );
    let from = per_element(Kind::List);
    add(
        "LRANGE 10",
        5000,
        Box::new(move |rng| {
            let c = pick(rng, &from);
            let start = rng.below(c.size - 10) as i64;
            Request::LRange { key: c.key, start, stop: start + 9 }
        }),
    );
    let from = per_element(Kind::Zset);
    add("ZRANGE 0 9", 5000, Box::new(move |rng| Request::ZRange { key: pick(rng, &from).key, start: 0, stop: 9, with_scores: false }));
    let from = per_element(Kind::Zset);
    add(
        "ZRANGE -10 -1",
        5000,
        Box::new(move |rng| Request::ZRange { key: pick(rng, &from).key, start: -10, stop: -1, with_scores: false }),
    );
    let from = per_element(Kind::Stream);
    add(
        "XRANGE 10",
        5000,
        Box::new(move |rng| {
            let c = pick(rng, &from);
            Request::XRange { key: c.key, start: format!("{}", 1 + rng.below(c.size - 10)), end: s("+"), count: Some(10) }
        }),
    );
    let from = hashes.clone();
    add(
        "HSCAN 10",
        5000,
        Box::new(move |rng| {
            let c = pick(rng, &from);
            let cursor = diskdb::scan::cursor_after(element(rng.below(c.size - 10)).as_bytes());
            Request::HScan { key: c.key, cursor, count: Some(10), pattern: None }
        }),
    );
    let from = medium(Kind::Hash);
    add("HGETALL, 130..500", 600, Box::new(move |rng| Request::HGetAll { key: pick(rng, &from).key }));
    let from = medium(Kind::Set);
    add("SMEMBERS, 130..500", 600, Box::new(move |rng| Request::SMembers { key: pick(rng, &from).key }));
    let from = medium(Kind::List);
    add("LRANGE 0 -1, 130..500", 600, Box::new(move |rng| Request::LRange { key: pick(rng, &from).key, start: 0, stop: -1 }));
    let from = medium(Kind::Zset);
    add(
        "ZRANGE 0 -1, 130..500",
        600,
        Box::new(move |rng| Request::ZRange { key: pick(rng, &from).key, start: 0, stop: -1, with_scores: false }),
    );
    let from = medium(Kind::Stream);
    add(
        "XRANGE - +, 130..500",
        600,
        Box::new(move |rng| Request::XRange { key: pick(rng, &from).key, start: s("-"), end: s("+"), count: None }),
    );
    let from = large(Kind::Hash);
    add("HGETALL, 5,000", 100, Box::new(move |rng| Request::HGetAll { key: pick(rng, &from).key }));
    workloads
}

fn write_workloads(collections: &[Collection]) -> Vec<Workload> {
    let per_element = |kind| of_kind(collections, kind, 130, usize::MAX);
    let pick = |rng: &mut Lcg, from: &Arc<Vec<Collection>>| -> Collection { from[rng.below(from.len())].clone() };
    let mut workloads: Vec<Workload> = Vec::new();
    workloads.push(Workload {
        name: "SET new key",
        samples: 5000,
        make: Box::new(|rng| Request::Set { key: format!("written:{:010}", rng.next()), value: s("value-00000000") }),
    });
    let from = per_element(Kind::Hash);
    workloads.push(Workload {
        name: "HSET new field",
        samples: 5000,
        make: Box::new(move |rng| Request::HSet { key: pick(rng, &from).key, field: format!("new-{:010}", rng.next()), value: s("v") }),
    });
    let from = per_element(Kind::Set);
    workloads.push(Workload {
        name: "SADD new member",
        samples: 5000,
        make: Box::new(move |rng| Request::SAdd { key: pick(rng, &from).key, members: vec![format!("new-{:010}", rng.next())] }),
    });
    let from = per_element(Kind::Zset);
    workloads.push(Workload {
        name: "ZADD new member",
        samples: 5000,
        make: Box::new(move |rng| Request::ZAdd { key: pick(rng, &from).key, members: vec![(0.5, format!("new-{:010}", rng.next()))] }),
    });
    let from = per_element(Kind::Set);
    workloads.push(Workload {
        name: "SADD 100 new members",
        samples: 1000,
        make: Box::new(move |rng| {
            let tag = rng.next();
            Request::SAdd { key: pick(rng, &from).key, members: (0..100).map(|i| format!("new-{:010}-{:02}", tag, i)).collect() }
        }),
    });
    workloads.push(Workload {
        name: "SADD 200 members to a new key",
        samples: 1000,
        make: Box::new(move |rng| {
            let tag = rng.next();
            Request::SAdd { key: format!("fresh:{:010}", tag), members: (0..200).map(|i| format!("new-{:010}-{:02}", tag, i)).collect() }
        }),
    });
    let from = per_element(Kind::List);
    workloads.push(Workload {
        name: "RPUSH one",
        samples: 5000,
        make: Box::new(move |rng| Request::RPush { key: pick(rng, &from).key, values: vec![s("pushed")] }),
    });
    workloads
}

async fn run_workloads(bench: &Bench, workloads: &[Workload], round: u64, cells: &mut [Samples]) {
    for (index, workload) in workloads.iter().enumerate() {
        let mut rng = Lcg(1000 * round + index as u64);
        for _ in 0..workload.samples {
            let request = (workload.make)(&mut rng);
            let undo = undo_of(&request);
            cells[index].add(bench.timed(request).await);
            if let Some(undo) = undo {
                bench.run(undo).await;
            }
        }
    }
}

fn print_workloads(title: &str, setups: &[Setup], workloads: &[Workload], cells: &[Vec<Samples>]) {
    println!();
    println!("{}", title);
    let mut titles = vec!["workload"];
    titles.extend(setups.iter().map(|setup| setup.name));
    header(&titles);
    for (index, workload) in workloads.iter().enumerate() {
        let mut line = vec![s(workload.name)];
        for per_setup in cells {
            line.push(per_setup[index].cell());
        }
        row(&line);
    }
}

const PROPERTIES: [&str; 3] =
    ["rocksdb.cur-size-all-mem-tables", "rocksdb.estimate-table-readers-mem", "rocksdb.block-cache-usage"];

#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn settings_on_a_mixed_database() {
    const ROUNDS: u64 = 3;
    report_resources("settings_on_a_mixed_database");
    let scale = scale();
    let collections = mixed_collections(scale);
    let strings = mixed_strings(scale);
    let mut setups = vec![Setup::format1()];
    setups.extend(settings());
    // The same setup twice: what two columns differ by when nothing does.
    setups.insert(2, Setup::format2("no settings, a second database", NONE));
    let elements: usize = collections.iter().map(|collection| collection.size).sum();
    println!("{} strings and {} collections holding {} entries; see `mixed_collections`", strings, collections.len(), elements);
    println!("each cell: median (99th percentile) microseconds per command over {} rounds; the setups alternate which goes first", ROUNDS);

    let mut benches = Vec::new();
    let mut facts: Vec<Vec<String>> = Vec::new();
    for setup in &setups {
        let started = Instant::now();
        let bench = open(*setup);
        build_mixed(&bench, &collections, strings).await;
        let built = started.elapsed();
        facts.push(vec![s(setup.name), format!("{:.1}", built.as_secs_f64()), format!("{}", bench.table_bytes()), levels(&bench)]);
        benches.push(bench);
    }

    let reads = read_workloads(&collections, strings);
    let writes = write_workloads(&collections);
    let rounds = |benches: &[Bench]| -> Vec<Vec<usize>> {
        (0..=ROUNDS as usize)
            .map(|round| {
                let mut order: Vec<usize> = (0..benches.len()).collect();
                if round % 2 == 1 {
                    order.reverse();
                }
                order
            })
            .collect()
    };

    // State 1: everything in table files.
    let mut cells: Vec<Vec<Samples>> = vec![vec![Samples::default(); reads.len()]; setups.len()];
    for (round, order) in rounds(&benches).into_iter().enumerate() {
        for index in order {
            // Round 0 is a warm-up.
            let mut scratch = vec![Samples::default(); reads.len()];
            let into = if round == 0 { &mut scratch } else { &mut cells[index] };
            run_workloads(&benches[index], &reads, round as u64, into).await;
        }
    }
    print_workloads("reads, everything in table files (one compacted level and newer files above it)", &setups, &reads, &cells);
    for (index, bench) in benches.iter().enumerate() {
        facts[index].push(format!("{}", bench.storage.rocksdb_property(PROPERTIES[1]).unwrap_or(0)));
    }

    // State 2: the same under a memtable that holds other keys.
    for bench in &benches {
        let mut rng = Lcg(77);
        for i in 0..mixed_strings(scale) / 2 {
            bench.run(Request::Set { key: format!("later:{:08}", i), value: noise(&mut rng, 60) }).await;
        }
        for i in 0..((200.0 * scale) as usize).max(2) {
            let later = Collection { kind: KINDS[i % 5], key: format!("later:collection:{:05}", i), size: 300 };
            add_elements(bench, &later, 0, 300).await;
        }
    }
    let mut cells: Vec<Vec<Samples>> = vec![vec![Samples::default(); reads.len()]; setups.len()];
    for (round, order) in rounds(&benches).into_iter().enumerate() {
        for index in order {
            let mut scratch = vec![Samples::default(); reads.len()];
            let into = if round == 0 { &mut scratch } else { &mut cells[index] };
            run_workloads(&benches[index], &reads, round as u64, into).await;
        }
    }
    print_workloads("reads, the same under a memtable holding other keys", &setups, &reads, &cells);
    for (index, bench) in benches.iter().enumerate() {
        for property in [PROPERTIES[0], PROPERTIES[2]] {
            facts[index].push(format!("{}", bench.storage.rocksdb_property(property).unwrap_or(0)));
        }
    }

    // Writes, in the same state. Each addition to a collection is removed
    // again, untimed.
    let mut cells: Vec<Vec<Samples>> = vec![vec![Samples::default(); writes.len()]; setups.len()];
    for (round, order) in rounds(&benches).into_iter().enumerate() {
        for index in order {
            let mut scratch = vec![Samples::default(); writes.len()];
            let into = if round == 0 { &mut scratch } else { &mut cells[index] };
            run_workloads(&benches[index], &writes, round as u64, into).await;
        }
    }
    print_workloads("writes", &setups, &writes, &cells);

    for (index, bench) in benches.iter().enumerate() {
        bench.flush().await;
        bench.storage.compact();
        facts[index].push(format!("{}", bench.table_bytes()));
    }
    println!();
    println!("size and memory");
    header(&[
        "setup",
        "build seconds",
        "table bytes as built",
        "table files per level (L0/L1/...)",
        "table readers' memory (index and filter blocks), bytes",
        "memtable bytes after the later writes",
        "block cache in use, bytes",
        "table bytes after a full compaction",
    ]);
    for line in facts {
        row(&line);
    }
}

// ---------------------------------------------------------------------------
// Table options on the mixed database, at the level of RocksDB
// ---------------------------------------------------------------------------

type Records = Vec<(Vec<u8>, Vec<u8>)>;

fn all_records(path: &Path) -> Records {
    let db = rocksdb::DB::open_for_read_only(&rocksdb::Options::default(), path, false).unwrap();
    db.iterator(rocksdb::IteratorMode::Start)
        .map(|entry| entry.map(|(key, value)| (key.to_vec(), value.to_vec())).unwrap())
        .collect()
}

/// Where the bytes of a format-2 database are, by kind of record: count,
/// key bytes and value bytes as stored, before compression.
fn breakdown(records: &Records) {
    use diskdb::storage::v2::header::{Encoding, Header, ValueType};
    let mut owner: HashMap<u64, ValueType> = HashMap::new();
    let mut sums: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    let mut count = |name: String, key: &[u8], value: &[u8]| {
        let sum = sums.entry(name).or_default();
        sum.0 += 1;
        sum.1 += key.len() as u64;
        sum.2 += value.len() as u64;
    };
    for (key, value) in records {
        if let KeyClass::Header = keys::classify(key) {
            let header = Header::decode(value).unwrap();
            let encoding = match header.encoding {
                Encoding::Raw => "raw",
                Encoding::Inline => "inline",
                Encoding::PerElement => "per-element",
            };
            if let Some(body) = header.per_element().unwrap() {
                owner.insert(body.cid(), header.value_type);
            }
            count(format!("header, {:?}, {}", header.value_type, encoding), key, value);
        }
    }
    for (key, value) in records {
        match keys::classify(key) {
            KeyClass::Header => {}
            KeyClass::Element { cid, part, .. } => {
                count(format!("element, {:?}, part {:02x}", owner.get(&cid).unwrap(), part), key, value)
            }
            KeyClass::Directory { .. } => count(s("directory record"), key, value),
            _ => count(s("other reserved record"), key, value),
        }
    }
    println!();
    println!("records of the format-2 database by kind (bytes as stored, before compression)");
    header(&["kind", "records", "key bytes", "value bytes", "bytes per record"]);
    let mut total = (0, 0, 0);
    for (name, (records, key_bytes, value_bytes)) in &sums {
        total = (total.0 + records, total.1 + key_bytes, total.2 + value_bytes);
        row(&[
            name.clone(),
            format!("{}", records),
            format!("{}", key_bytes),
            format!("{}", value_bytes),
            format!("{:.1}", (key_bytes + value_bytes) as f64 / *records as f64),
        ]);
    }
    row(&[s("all"), format!("{}", total.0), format!("{}", total.1), format!("{}", total.2), format!("{:.1}", (total.1 + total.2) as f64 / total.0 as f64)]);
}

struct TableVariant {
    name: &'static str,
    extractor: bool,
    hash_index: bool,
    block_size: usize,
    restart_interval: i32,
    compression: rocksdb::DBCompressionType,
    bloom_bits: f64,
}

impl TableVariant {
    fn options(&self, cache_bytes: usize) -> rocksdb::Options {
        let mut opts = rocksdb::Options::default();
        opts.create_if_missing(true);
        opts.set_compression_type(self.compression);
        let mut table = rocksdb::BlockBasedOptions::default();
        if self.bloom_bits > 0.0 {
            table.set_bloom_filter(self.bloom_bits, false);
        }
        table.set_block_cache(&rocksdb::Cache::new_lru_cache(cache_bytes));
        table.set_block_size(self.block_size);
        table.set_block_restart_interval(self.restart_interval);
        if self.hash_index {
            table.set_data_block_index_type(rocksdb::DataBlockIndexType::BinaryAndHash);
        }
        opts.set_block_based_table_factory(&table);
        if self.extractor {
            opts.set_prefix_extractor(rocksdb::SliceTransform::create(
                keys::PREFIX_EXTRACTOR_NAME,
                keys::prefix_of,
                Some(keys::prefix_in_domain),
            ));
        }
        opts
    }
}

#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn table_options_on_a_mixed_database() {
    use rocksdb::DBCompressionType::{Lz4, None as Uncompressed, Zstd};
    report_resources("table_options_on_a_mixed_database");
    let scale = scale();
    let collections = mixed_collections(scale);
    let strings = mixed_strings(scale);
    let mut sizes: Vec<(u64, u64)> = Vec::new();
    let mut records = Records::new();
    for format in [1, 2] {
        let setup = if format == 1 { Setup::format1() } else { Setup::format2("no settings", NONE) };
        let bench = open(setup);
        build_mixed(&bench, &collections, strings).await;
        let built = bench.table_bytes();
        bench.storage.compact();
        sizes.push((built, bench.table_bytes()));
        if format == 2 {
            let path = bench.path.clone();
            let Bench { storage, executor, _dir, .. } = bench;
            drop(executor);
            drop(storage);
            records = all_records(&path);
        }
    }
    println!("the mixed database of `settings_on_a_mixed_database`, with the server's table options (LZ4, 4 KiB blocks, 10-bit bloom filter)");
    header(&["format", "table bytes as built", "after a full compaction"]);
    row(&[s("1"), format!("{}", sizes[0].0), format!("{}", sizes[0].1)]);
    row(&[s("2"), format!("{}", sizes[1].0), format!("{}", sizes[1].1)]);
    row(&[s("2 / 1"), format!("{:.2}", sizes[1].0 as f64 / sizes[0].0 as f64), format!("{:.2}", sizes[1].1 as f64 / sizes[0].1 as f64)]);
    breakdown(&records);

    let base = TableVariant { name: "", extractor: false, hash_index: false, block_size: 4096, restart_interval: 16, compression: Lz4, bloom_bits: 10.0 };
    let variants = [
        TableVariant { name: "the server's options (LZ4, 4 KiB blocks, restart interval 16, 10-bit whole-key bloom)", ..base },
        TableVariant { name: "no compression", compression: Uncompressed, ..base },
        TableVariant { name: "no bloom filter", bloom_bits: 0.0, ..base },
        TableVariant { name: "+ prefix extractor (prefix entries in the filter)", extractor: true, ..base },
        TableVariant { name: "+ data-block hash index", hash_index: true, ..base },
        TableVariant { name: "restart interval 4", restart_interval: 4, ..base },
        TableVariant { name: "restart interval 64", restart_interval: 64, ..base },
        TableVariant { name: "16 KiB blocks", block_size: 16 * 1024, ..base },
        TableVariant { name: "16 KiB blocks, restart interval 64", block_size: 16 * 1024, restart_interval: 64, ..base },
        TableVariant { name: "Zstandard", compression: Zstd, ..base },
        TableVariant { name: "Zstandard, 16 KiB blocks", compression: Zstd, block_size: 16 * 1024, ..base },
    ];
    // The records of the largest collection, for the scan, and a sample of
    // element keys and of header keys for the point reads.
    let mut sizes_by_cid: HashMap<u64, usize> = HashMap::new();
    let mut element_keys = Vec::new();
    let mut header_keys = Vec::new();
    for (index, (key, _)) in records.iter().enumerate() {
        match keys::classify(key) {
            KeyClass::Element { cid, .. } => {
                *sizes_by_cid.entry(cid).or_default() += 1;
                if index % 97 == 0 {
                    element_keys.push(key.clone());
                }
            }
            KeyClass::Header if index % 23 == 0 => header_keys.push(key.clone()),
            _ => {}
        }
    }
    let (&largest, &largest_records) = sizes_by_cid.iter().max_by_key(|(cid, count)| (**count, **cid)).unwrap();
    println!();
    println!("the same {} records written in key order to a database with other table options, flushed and compacted", records.len());
    println!("times: median of 7 passes, nanoseconds per record or per read; 'cached' with a 512 MiB block cache after a warm-up,");
    println!("'uncached' with a 1 MiB block cache, so that nearly every block is read from the operating system's page cache, verified and decompressed");
    header(&[
        "table options",
        "table bytes",
        "against the server's",
        "scan of one collection, cached, ns/record",
        "scan, uncached",
        "element point read, cached, ns",
        "element point read, uncached",
        "header point read, cached",
        "header point read, uncached",
    ]);
    let mut baseline = 0u64;
    for variant in &variants {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        {
            let db = rocksdb::DB::open(&variant.options(64 << 20), &path).unwrap();
            for chunk in records.chunks(5000) {
                let mut batch = rocksdb::WriteBatch::default();
                for (key, value) in chunk {
                    batch.put(key, value);
                }
                db.write(batch).unwrap();
            }
            db.flush().unwrap();
            db.compact_range::<&[u8], &[u8]>(None, None);
        }
        let bytes = table_bytes(&path);
        if baseline == 0 {
            baseline = bytes;
        }
        let mut line = vec![s(variant.name), format!("{}", bytes), format!("{:.3}", bytes as f64 / baseline as f64)];
        let mut scans = Vec::new();
        let mut elements = Vec::new();
        let mut headers = Vec::new();
        for cache in [512usize << 20, 1 << 20] {
            let db = rocksdb::DB::open(&variant.options(cache), &path).unwrap();
            let mut scan_times = Vec::new();
            let mut element_times = Vec::new();
            let mut header_times = Vec::new();
            for pass in 0..8 {
                let start = Instant::now();
                let mut scan = PartScan::new(&db, largest, keys::PART_MAIN);
                scan.first();
                let mut seen = 0usize;
                while let Some((suffix, value)) = scan.current().unwrap() {
                    seen += suffix.len() + value.len();
                    scan.next();
                }
                std::hint::black_box(seen);
                let scan_time = start.elapsed().as_nanos() as f64 / largest_records as f64;
                let start = Instant::now();
                for key in &element_keys {
                    std::hint::black_box(db.get_pinned(key).unwrap());
                }
                let element_time = start.elapsed().as_nanos() as f64 / element_keys.len() as f64;
                let start = Instant::now();
                for key in &header_keys {
                    std::hint::black_box(db.get_pinned(key).unwrap());
                }
                let header_time = start.elapsed().as_nanos() as f64 / header_keys.len() as f64;
                if pass > 0 {
                    scan_times.push(scan_time);
                    element_times.push(element_time);
                    header_times.push(header_time);
                }
            }
            scans.push(spread(&scan_times).0);
            elements.push(spread(&element_times).0);
            headers.push(spread(&header_times).0);
        }
        for values in [scans, elements, headers] {
            line.push(format!("{:.0}", values[0]));
            line.push(format!("{:.0}", values[1]));
        }
        row(&line);
    }
    println!("(the scan covers the {} records of collection {}; the sorted-set collections count both parts)", largest_records, largest);
}

// ---------------------------------------------------------------------------
// Where the time of a whole-collection read goes
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn whole_collection_scan() {
    const SIZE: usize = 100_000;
    const PASSES: usize = 15;
    let per_entry = |times: &[f64]| format!("{:.1}", spread(times).0 / SIZE as f64);
    println!("one hash of {} fields (`member-00000000` -> `value-00000000`), stored whole and flushed; median of {} passes, nanoseconds per field", SIZE, PASSES);
    header(&["what", "ns per field"]);
    for setup in [Setup::format1(), Setup::format2("format 2, no settings", NONE), Setup::format2("format 2, defaults", Format2Tuning::default())] {
        let bench = open(setup);
        bench.storage.set("c", whole(Kind::Hash, SIZE, "")).await.unwrap();
        bench.flush().await;
        let mut hgetall = Vec::new();
        let mut walk = Vec::new();
        for pass in 0..=PASSES {
            let nanos = bench.timed(Request::HGetAll { key: key() }).await as f64;
            let start = Instant::now();
            let mut cursor = s("0");
            loop {
                let reply = bench.run(Request::HScan { key: key(), cursor, count: Some(1000), pattern: None }).await;
                let Response::Array(parts) = reply else { panic!() };
                let Response::String(Some(next)) = &parts[0] else { panic!() };
                if next == "0" {
                    break;
                }
                cursor = next.clone();
            }
            let walked = start.elapsed().as_nanos() as f64;
            if pass > 0 {
                hgetall.push(nanos);
                walk.push(walked);
            }
        }
        row(&[format!("{}: HGETALL", setup.name), per_entry(&hgetall)]);
        row(&[format!("{}: HSCAN walk, COUNT 1000", setup.name), per_entry(&walk)]);
        if setup.format == 1 {
            let mut decode = Vec::new();
            for _ in 0..PASSES {
                let start = Instant::now();
                std::hint::black_box(bench.storage.get("c").await.unwrap());
                decode.push(start.elapsed().as_nanos() as f64);
            }
            row(&[s("format 1: read and decode the value (Storage::get)"), per_entry(&decode)]);
            continue;
        }
        let report = bench.storage.check().unwrap().unwrap();
        let cid = report.collections[0].body.cid();
        let path = bench.path.clone();
        let options = setup.options();
        let Bench { storage, executor, _dir, .. } = bench;
        drop(executor);
        drop(storage);
        // The iterator alone, on the database opened directly with the
        // options the server uses.
        let db = rocksdb::DB::open(&format2_database_options(&options), &path).unwrap();
        let mut variants: Vec<(String, Box<dyn Fn() -> rocksdb::ReadOptions>)> = Vec::new();
        let bounds = move || {
            let (from, to) = keys::part_range(cid, keys::PART_MAIN);
            let mut read = rocksdb::ReadOptions::default();
            read.set_iterate_lower_bound(from);
            read.set_iterate_upper_bound(to);
            read
        };
        variants.push((s("total-order seek"), Box::new(move || {
            let mut read = bounds();
            read.set_total_order_seek(true);
            read
        })));
        if setup.tuning.prefix_extractor {
            variants.push((s("prefix seek"), Box::new(bounds)));
        }
        variants.push((s("total-order, fill_cache(false)"), Box::new(move || {
            let mut read = bounds();
            read.set_total_order_seek(true);
            read.fill_cache(false);
            read
        })));
        variants.push((s("total-order, readahead 2 MiB"), Box::new(move || {
            let mut read = bounds();
            read.set_total_order_seek(true);
            read.set_readahead_size(2 << 20);
            read
        })));
        variants.push((s("total-order, pin_data"), Box::new(move || {
            let mut read = bounds();
            read.set_total_order_seek(true);
            read.set_pin_data(true);
            read
        })));
        variants.push((s("total-order, verify_checksums(false)"), Box::new(move || {
            let mut read = bounds();
            read.set_total_order_seek(true);
            read.set_verify_checksums(false);
            read
        })));
        for (name, make) in &variants {
            let mut times = Vec::new();
            for pass in 0..=PASSES {
                let start = Instant::now();
                let mut iterator = db.raw_iterator_opt(make());
                iterator.seek(keys::part_prefix(cid, keys::PART_MAIN));
                let mut bytes = 0usize;
                while let (Some(key), Some(value)) = (iterator.key(), iterator.value()) {
                    bytes += key.len() + value.len();
                    iterator.next();
                }
                std::hint::black_box(bytes);
                if pass > 0 {
                    times.push(start.elapsed().as_nanos() as f64);
                }
            }
            row(&[format!("{}: RocksDB iterator only, {}", setup.name, name), per_entry(&times)]);
        }
        // The iterator through `PartScan`, and with the two strings a reply
        // needs for every field.
        for (name, mode) in [("total-order", SeekMode::TotalOrder), ("prefix", SeekMode::Prefix)] {
            if mode == SeekMode::Prefix && !setup.tuning.prefix_extractor {
                continue;
            }
            let mut plain = Vec::new();
            let mut with_strings = Vec::new();
            for pass in 0..=PASSES {
                let start = Instant::now();
                let mut scan = PartScan::with_mode(&db, cid, keys::PART_MAIN, mode);
                scan.first();
                let mut bytes = 0usize;
                while let Some((suffix, value)) = scan.current().unwrap() {
                    bytes += suffix.len() + value.len();
                    scan.next();
                }
                std::hint::black_box(bytes);
                let plain_time = start.elapsed().as_nanos() as f64;
                let start = Instant::now();
                let mut scan = PartScan::with_mode(&db, cid, keys::PART_MAIN, mode);
                scan.first();
                let mut reply = Vec::new();
                while let Some((suffix, value)) = scan.current().unwrap() {
                    reply.push(Response::String(Some(std::str::from_utf8(suffix).unwrap().to_string())));
                    reply.push(Response::String(Some(std::str::from_utf8(value).unwrap().to_string())));
                    scan.next();
                }
                std::hint::black_box(reply);
                if pass > 0 {
                    plain.push(plain_time);
                    with_strings.push(start.elapsed().as_nanos() as f64);
                }
            }
            row(&[format!("{}: PartScan, {}", setup.name, name), per_entry(&plain)]);
            row(&[format!("{}: PartScan, {}, building the reply's strings", setup.name, name), per_entry(&with_strings)]);
        }
    }
}

// ---------------------------------------------------------------------------
// Opening a database
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn open_time() {
    const RUNS: usize = 9;
    let scale = scale() * 0.25;
    let collections = mixed_collections(scale);
    let strings = mixed_strings(scale);
    println!("milliseconds to open, median of {} (least..greatest); the mixed database at a quarter of its size", RUNS);
    header(&["setup", "table bytes", "after a clean close (nothing in the log)", "with about 20 MiB of unflushed writes in the log"]);
    let setups = [
        Setup::format1(),
        Setup::format2("format 2, no settings (one open)", NONE),
        Setup::format2("format 2, defaults (opened twice)", Format2Tuning::default()),
    ];
    for setup in setups {
        let mut bench = open(setup);
        build_mixed(&bench, &collections, strings).await;
        let mut clean = Vec::new();
        let mut replay = Vec::new();
        for run in 0..RUNS {
            let start = Instant::now();
            bench = bench.reopen();
            clean.push(start.elapsed().as_secs_f64() * 1000.0);
            let mut rng = Lcg(run as u64);
            for i in 0..150_000 {
                bench.run(Request::Set { key: format!("log:{}:{:08}", run % 2, i), value: noise(&mut rng, 100) }).await;
            }
            let start = Instant::now();
            bench = bench.reopen();
            replay.push(start.elapsed().as_secs_f64() * 1000.0);
            // The replayed writes are in a table file now.
        }
        let cell = |values: &[f64]| {
            let (median, least, greatest) = spread(values);
            format!("{:.1} ({:.1}..{:.1})", median, least, greatest)
        };
        row(&[s(setup.name), format!("{}", bench.table_bytes()), cell(&clean), cell(&replay)]);
    }
}

// ---------------------------------------------------------------------------
// Tombstones
// ---------------------------------------------------------------------------

const PROBE_HASHES: usize = 100;
const PROBE_FIELDS: usize = 300;
const CHURN_MEMBERS: usize = 130;

fn churn_members() -> Vec<String> {
    (0..CHURN_MEMBERS).map(element).collect()
}

/// What stays in the database while collections come and go: 100,000
/// strings and 100 hashes of 300 fields, compacted.
async fn tombstone_base(bench: &Bench) {
    for i in 0..100_000 {
        bench.run(Request::Set { key: string_key(i), value: format!("value-{:08}", i) }).await;
    }
    for i in 0..PROBE_HASHES {
        for field in 0..PROBE_FIELDS {
            bench.run(Request::HSet { key: format!("probe:{:03}", i), field: element(field), value: mixed_value(field) }).await;
        }
    }
    bench.flush().await;
    bench.storage.compact();
}

const PROBES: [&str; 6] = ["GET hit", "GET miss", "HGET hit", "HGETALL of 300", "SADD of 130 to a new key", "SET new key"];

/// The read and write latencies that are watched, as they are right now.
async fn probe(bench: &Bench, serial: &mut usize) -> Vec<Samples> {
    let mut cells = vec![Samples::default(); PROBES.len()];
    let mut rng = Lcg(*serial as u64 + 5);
    for _ in 0..2000 {
        cells[0].add(bench.timed(Request::Get { key: string_key(rng.below(100_000)) }).await);
        cells[1].add(bench.timed(Request::Get { key: format!("nobody:{:08}", rng.below(100_000)) }).await);
        let hash = format!("probe:{:03}", rng.below(PROBE_HASHES));
        cells[2].add(bench.timed(Request::HGet { key: hash, field: element(rng.below(PROBE_FIELDS)) }).await);
    }
    for _ in 0..200 {
        let hash = format!("probe:{:03}", rng.below(PROBE_HASHES));
        cells[3].add(bench.timed(Request::HGetAll { key: hash }).await);
        *serial += 1;
        let key = format!("probe-new:{:09}", *serial);
        cells[4].add(bench.timed(Request::SAdd { key: key.clone(), members: churn_members() }).await);
        cells[5].add(bench.timed(Request::Set { key: format!("probe-string:{:09}", *serial), value: s("v") }).await);
        // Leave no new collection behind; this delete is one more
        // tombstone among the many.
        bench.run(Request::Del { keys: vec![key] }).await;
    }
    cells
}

fn probe_row(state: &str, bench: &Bench, cells: &[Samples]) {
    let mut line = vec![s(state)];
    line.extend(cells.iter().map(|cell| cell.cell()));
    line.push(format!("{}", table_files(&bench.path)));
    line.push(format!("{}", bench.table_bytes() >> 20));
    line.push(format!("{}", bench.storage.rocksdb_property("rocksdb.cur-size-all-mem-tables").unwrap_or(0) >> 20));
    row(&line);
}

fn probe_header() {
    let mut titles = vec!["state"];
    titles.extend(PROBES);
    titles.extend(["table files", "table MiB", "memtable MiB"]);
    header(&titles);
}

fn churn_count() -> usize {
    std::env::var("DISKDB_BENCH_CHURN").ok().and_then(|text| text.parse().ok()).unwrap_or(100_000)
}

#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn teardown_tombstones() {
    let count = churn_count();
    let segment = count / 10;
    report_resources("teardown_tombstones");
    println!("each cell: median (99th percentile) microseconds per command");
    for setup in [Setup::format2("format 2, defaults", Format2Tuning::default()), Setup::format2("format 2, no settings", NONE)] {
        // Scenario A: each collection is created and deleted at once.
        let bench = open(setup);
        tombstone_base(&bench).await;
        let mut serial = 0;
        println!();
        println!("{}: {} sets of {} members, each created (one SADD) and deleted (DEL) before the next", setup.name, count, CHURN_MEMBERS);
        probe_header();
        probe_row("before", &bench, &probe(&bench, &mut serial).await);
        let mut during: Vec<Vec<String>> = Vec::new();
        for part in 0..10 {
            let mut create = Samples::default();
            let mut delete = Samples::default();
            let mut read_after = Samples::default();
            let mut rng = Lcg(part as u64);
            for i in 0..segment {
                let key = format!("churn:{:07}", part * segment + i);
                create.add(bench.timed(Request::SAdd { key: key.clone(), members: churn_members() }).await);
                delete.add(bench.timed(Request::Del { keys: vec![key] }).await);
                // The first read after a range delete.
                read_after.add(bench.timed(Request::Get { key: string_key(rng.below(100_000)) }).await);
            }
            during.push(vec![
                format!("{}", (part + 1) * segment),
                create.cell(),
                delete.cell(),
                read_after.cell(),
                micros(read_after.quantile(1.0)),
                format!("{}", table_files(&bench.path)),
                format!("{}", bench.storage.rocksdb_property("rocksdb.cur-size-all-mem-tables").unwrap_or(0) >> 20),
            ]);
        }
        probe_row("after, as it is", &bench, &probe(&bench, &mut serial).await);
        bench.flush().await;
        probe_row("after a flush", &bench, &probe(&bench, &mut serial).await);
        bench.storage.compact();
        probe_row("after a full compaction", &bench, &probe(&bench, &mut serial).await);
        header(&["collections so far", "SADD of 130", "DEL", "GET straight after the DEL", "worst such GET", "table files", "memtable MiB"]);
        for line in during {
            row(&line);
        }
        drop(bench);

        // Scenario B: all the collections exist, in table files, and are
        // then deleted one after the other. Nothing but tombstones is
        // written, so they all gather in one memtable.
        let bench = open(setup);
        tombstone_base(&bench).await;
        for i in 0..count {
            bench.run(Request::SAdd { key: format!("churn:{:07}", i), members: churn_members() }).await;
        }
        bench.flush().await;
        bench.storage.compact();
        let mut serial = 0;
        println!();
        println!("{}: {} sets of {} members made first and compacted, then deleted one after the other", setup.name, count, CHURN_MEMBERS);
        probe_header();
        probe_row("before the deletes", &bench, &probe(&bench, &mut serial).await);
        let mut during: Vec<Vec<String>> = Vec::new();
        for part in 0..10 {
            let mut delete = Samples::default();
            let mut read_after = Samples::default();
            let mut hget_after = Samples::default();
            let mut rng = Lcg(part as u64);
            for i in 0..segment {
                delete.add(bench.timed(Request::Del { keys: vec![format!("churn:{:07}", part * segment + i)] }).await);
                read_after.add(bench.timed(Request::Get { key: string_key(rng.below(100_000)) }).await);
                let hash = format!("probe:{:03}", rng.below(PROBE_HASHES));
                hget_after.add(bench.timed(Request::HGet { key: hash, field: element(rng.below(PROBE_FIELDS)) }).await);
            }
            during.push(vec![
                format!("{}", (part + 1) * segment),
                delete.cell(),
                read_after.cell(),
                micros(read_after.quantile(1.0)),
                hget_after.cell(),
                format!("{}", bench.storage.rocksdb_property("rocksdb.cur-size-all-mem-tables").unwrap_or(0) >> 10),
            ]);
        }
        probe_row("after the deletes, as it is", &bench, &probe(&bench, &mut serial).await);
        bench.flush().await;
        probe_row("after a flush", &bench, &probe(&bench, &mut serial).await);
        bench.storage.compact();
        probe_row("after a full compaction", &bench, &probe(&bench, &mut serial).await);
        header(&["collections deleted", "DEL", "GET straight after the DEL", "worst such GET", "HGET after that", "memtable KiB"]);
        for line in during {
            row(&line);
        }
    }
}

/// Point tombstones inside a live collection: a sorted set whose scores
/// keep changing, a hash and a set whose members come and go, a list used
/// as a queue.
#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn churn_inside_a_collection() {
    const SIZE: usize = 1000;
    let checkpoints = [0usize, 1_000, 10_000, 100_000];
    println!("one collection of {} entries; each cell: median (99th percentile) microseconds per command, 300 samples (2000 for the point reads)", SIZE);
    for kind in [Kind::Zset, Kind::Hash, Kind::List] {
        let reads: Vec<(&'static str, usize, fn(usize) -> Request)> = match kind {
            Kind::Zset => vec![
                ("ZSCORE", 2000, |i| Request::ZScore { key: key(), member: element(i % SIZE) }),
                ("ZRANGE 0 9", 300, |_| Request::ZRange { key: key(), start: 0, stop: 9, with_scores: false }),
                ("ZRANGE -10 -1", 300, |_| Request::ZRange { key: key(), start: -10, stop: -1, with_scores: false }),
                ("ZRANGE 0 -1", 300, |_| Request::ZRange { key: key(), start: 0, stop: -1, with_scores: false }),
            ],
            Kind::Hash => vec![
                ("HGET", 2000, |i| Request::HGet { key: key(), field: element(i % SIZE) }),
                ("HSCAN 10 from the start", 300, |_| Request::HScan { key: key(), cursor: s("0"), count: Some(10), pattern: None }),
                ("HGETALL", 300, |_| Request::HGetAll { key: key() }),
            ],
            _ => vec![
                ("LRANGE 0 9", 300, |_| Request::LRange { key: key(), start: 0, stop: 9 }),
                ("LRANGE -10 -1", 300, |_| Request::LRange { key: key(), start: -10, stop: -1 }),
                ("LRANGE 0 -1", 300, |_| Request::LRange { key: key(), start: 0, stop: -1 }),
            ],
        };
        let what = match kind {
            Kind::Zset => "sorted set: each change is a ZADD of an existing member with a new score",
            Kind::Hash => "hash: each change is an HSET of a new field and an HDEL of the oldest of the added ones (the hash keeps its size)",
            _ => "list as a queue: each change is an RPUSH and an LPOP",
        };
        println!();
        println!("{}", what);
        let mut titles = vec!["setup", "changes so far"];
        titles.extend(reads.iter().map(|(name, _, _)| *name));
        header(&titles);
        for setup in [Setup::format1(), Setup::format2("format 2, defaults", Format2Tuning::default())] {
            let bench = open(setup);
            bench.storage.set("c", whole(kind, SIZE, "")).await.unwrap();
            bench.flush().await;
            let mut rng = Lcg(3);
            let mut done = 0usize;
            let measure = |state: String| {
                let bench = &bench;
                let reads = &reads;
                async move {
                    let mut line = vec![s(setup.name), state];
                    for (_, samples, make) in reads {
                        let mut cell = Samples::default();
                        for i in 0..*samples {
                            cell.add(bench.timed(make(i * 7)).await);
                        }
                        line.push(cell.cell());
                    }
                    row(&line);
                }
            };
            for checkpoint in checkpoints {
                // Format 1 rewrites the whole value at every change; a
                // tenth of the changes shows what there is to see.
                let target = if setup.format == 1 { checkpoint / 10 } else { checkpoint };
                while done < target {
                    match kind {
                        Kind::Zset => {
                            let member = element(rng.below(SIZE));
                            bench.run(Request::ZAdd { key: key(), members: vec![(rng.below(1_000_000) as f64, member)] }).await;
                        }
                        Kind::Hash => {
                            bench.run(Request::HSet { key: key(), field: format!("churn-{:08}", done), value: s("v") }).await;
                            if done >= 100 {
                                bench.run(Request::HDel { key: key(), fields: vec![format!("churn-{:08}", done - 100)] }).await;
                            }
                        }
                        _ => {
                            bench.run(Request::RPush { key: key(), values: vec![format!("pushed-{:08}", done)] }).await;
                            bench.run(Request::LPop { key: key(), count: None }).await;
                        }
                    }
                    done += 1;
                }
                measure(format!("{}", done)).await;
            }
            bench.flush().await;
            measure(format!("{}, flushed", done)).await;
            bench.storage.compact();
            measure(format!("{}, compacted", done)).await;
        }
    }
}

/// Bytes of every table file RocksDB has written in a database directory
/// since the database was made, by flushes and by compactions: the sum of
/// `file_size` over the `table_file_creation` events of its info logs.
/// RocksDB writes its log through a buffer, so the database must be closed.
fn table_bytes_written(path: &Path) -> u64 {
    let mut total = 0;
    for entry in std::fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        if !entry.file_name().to_string_lossy().starts_with("LOG") {
            continue;
        }
        let text = String::from_utf8_lossy(&std::fs::read(entry.path()).unwrap()).to_string();
        for line in text.lines().filter(|line| line.contains("\"event\": \"table_file_creation\"")) {
            let size = line.split("\"file_size\": ").nth(1).expect("a file size");
            let digits: String = size.chars().take_while(|c| c.is_ascii_digit()).collect();
            total += digits.parse::<u64>().unwrap();
        }
    }
    total
}

/// "median (p99) [worst]" in microseconds.
fn cell_with_worst(samples: &Samples) -> String {
    if samples.0.is_empty() {
        return "-".to_string();
    }
    format!("{} [{}]", samples.cell(), micros(samples.quantile(1.0)))
}

fn churn_filler_key(i: usize) -> String {
    format!("filler:{:08}", i)
}

/// One change to the churned collection at `key()`.
async fn churn_change(bench: &Bench, kind: Kind, size: usize, done: usize, rng: &mut Lcg, writes: &mut Samples) {
    match kind {
        Kind::Zset => {
            let member = element(rng.below(size));
            let score = rng.below(1_000_000) as f64;
            writes.add(bench.timed(Request::ZAdd { key: key(), members: vec![(score, member)] }).await);
        }
        _ => {
            writes.add(bench.timed(Request::HSet { key: key(), field: format!("churn-{:08}", done), value: s("v") }).await);
            if done >= 100 {
                writes.add(bench.timed(Request::HDel { key: key(), fields: vec![format!("churn-{:08}", done - 100)] }).await);
            }
        }
    }
}

/// The background compaction of churned collections
/// (`Format2Tuning::churn_compaction_limit`): the two worst cases of
/// `churn_inside_a_collection` again, with the collection alone in its
/// database and beside other data, read while it is changed and left
/// unread, at several limits.
#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn churn_compaction() {
    const SIZE: usize = 1000;
    const READ_EVERY: usize = 500;
    let changes = churn_count();
    let filler = (1_000_000.0 * scale()) as usize;
    report_resources("churn_compaction");
    let limit = |limit: u32| Format2Tuning { churn_compaction_limit: limit, ..Format2Tuning::default() };
    let setups = [
        Setup::format1(),
        Setup::format2("format 2, never", limit(0)),
        Setup::format2("format 2, limit 200", limit(200)),
        Setup::format2("format 2, limit 2,000 (the default)", Format2Tuning::default()),
        Setup::format2("format 2, limit 20,000", limit(20_000)),
    ];
    assert_eq!(Format2Tuning::default().churn_compaction_limit, 2000);
    println!(
        "one collection of {} entries and {} changes to it (format 1: a tenth of them); \
         cells are median (99th percentile) [worst] microseconds per command",
        SIZE, changes
    );
    for beside in [0, filler] {
        for kind in [Kind::Hash, Kind::Zset] {
            let (whole_name, short_name): (&str, &str) = match kind {
                Kind::Zset => ("ZRANGE 0 -1", "ZRANGE 0 9"),
                _ => ("HGETALL", "HSCAN 10 from the start"),
            };
            let whole_read = move || match kind {
                Kind::Zset => Request::ZRange { key: key(), start: 0, stop: -1, with_scores: false },
                _ => Request::HGetAll { key: key() },
            };
            let short_read = move || match kind {
                Kind::Zset => Request::ZRange { key: key(), start: 0, stop: 9, with_scores: false },
                _ => Request::HScan { key: key(), cursor: s("0"), count: Some(10), pattern: None },
            };
            let change_name = match kind {
                Kind::Zset => "ZADD of a member with a new score",
                _ => "HSET of a new field, HDEL of an older one",
            };
            for read_while_changing in [true, false] {
                println!();
                println!(
                    "{}; {}; {}",
                    match kind {
                        Kind::Zset => "sorted set, every change gives a member a new score",
                        _ => "hash, every change adds a field and removes the one added 100 changes before",
                    },
                    if beside == 0 {
                        s("alone in its database")
                    } else {
                        format!("beside {} strings of 200 bytes, one of which is overwritten every tenth change", beside)
                    },
                    if read_while_changing {
                        format!("read 5 times each way after every {} changes", READ_EVERY)
                    } else {
                        s("not read until the changes are over")
                    }
                );
                let during = format!("{} during", whole_name);
                let during_short = format!("{} during", short_name);
                let first = format!("first {} after", whole_name);
                let later = format!("{} once the compactions are over", whole_name);
                let later_short = format!("{} then", short_name);
                header(&[
                    "setup",
                    change_name,
                    &during,
                    &during_short,
                    &first,
                    "ms until the compactions asked for by then are over",
                    &later,
                    &later_short,
                    "asked / looks / compactions",
                    "seconds for the changes",
                    "table MiB written meanwhile",
                    "table MiB at the end",
                ]);
                for setup in setups {
                    let bench = open(setup);
                    let mut rng = Lcg(17);
                    for i in 0..beside {
                        bench.run(Request::Set { key: churn_filler_key(i), value: noise(&mut rng, 200) }).await;
                    }
                    bench.storage.set(&key(), whole(kind, SIZE, "")).await.unwrap();
                    bench.flush().await;
                    bench.storage.compact();
                    // Closed, so that RocksDB's log is complete.
                    let bench = bench.reopen();
                    let written_before = table_bytes_written(&bench.path);
                    // Format 1 rewrites the whole value at every change.
                    let changes = if setup.format == 1 { changes / 10 } else { changes };

                    let mut writes = Samples::default();
                    let mut whole_during = Samples::default();
                    let mut short_during = Samples::default();
                    let started = Instant::now();
                    for done in 0..changes {
                        churn_change(&bench, kind, SIZE, done, &mut rng, &mut writes).await;
                        if beside > 0 && done % 10 == 0 {
                            bench.run(Request::Set { key: churn_filler_key(rng.below(beside)), value: noise(&mut rng, 200) }).await;
                        }
                        if read_while_changing && done % READ_EVERY == READ_EVERY - 1 {
                            for _ in 0..5 {
                                whole_during.add(bench.timed(whole_read()).await);
                                short_during.add(bench.timed(short_read()).await);
                            }
                        }
                    }
                    let seconds = started.elapsed().as_secs_f64();
                    let first_read = bench.timed(whole_read()).await;
                    bench.timed(short_read()).await;
                    // A read that finds too many tombstones asks for a
                    // compaction; one that came while another compaction
                    // was running asked for nothing, and the next one
                    // does. Until no read asks.
                    let waiting = Instant::now();
                    let long = std::time::Duration::from_secs(600);
                    assert!(bench.storage.wait_for_churn_compactions(long));
                    let waited = waiting.elapsed().as_secs_f64() * 1000.0;
                    for _ in 0..10 {
                        let asked = bench.storage.format2_counters().unwrap_or_default().churn_requests;
                        bench.run(whole_read()).await;
                        bench.run(short_read()).await;
                        assert!(bench.storage.wait_for_churn_compactions(long));
                        if bench.storage.format2_counters().unwrap_or_default().churn_requests == asked {
                            break;
                        }
                    }
                    let mut whole_after = Samples::default();
                    let mut short_after = Samples::default();
                    for _ in 0..100 {
                        whole_after.add(bench.timed(whole_read()).await);
                        short_after.add(bench.timed(short_read()).await);
                    }
                    let counters = bench.storage.format2_counters().unwrap_or_default();
                    let bench = bench.reopen();
                    let written = table_bytes_written(&bench.path) - written_before;
                    row(&[
                        s(setup.name),
                        cell_with_worst(&writes),
                        cell_with_worst(&whole_during),
                        cell_with_worst(&short_during),
                        micros(first_read as f64),
                        format!("{:.1}", waited),
                        whole_after.cell(),
                        short_after.cell(),
                        format!("{} / {} / {}", counters.churn_requests, counters.churn_looks, counters.churn_compactions),
                        format!("{:.2}", seconds),
                        format!("{:.1}", written as f64 / 1048576.0),
                        format!("{:.1}", bench.table_bytes() as f64 / 1048576.0),
                    ]);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Inline against per element; the thresholds
// ---------------------------------------------------------------------------

const EVERYTHING_INLINE: (usize, usize) = (usize::MAX, usize::MAX);
const NOTHING_INLINE: (usize, usize) = (0, 0);

/// Both encodings of the same collections, at sizes around the thresholds:
/// 200 collections of one size and type to a database.
#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn inline_against_per_element() {
    const COLLECTIONS: usize = 200;
    let sizes = sizes_from_env(&[8, 16, 32, 64, 128, 256, 512, 1024, 2048]);
    let pads: [(&str, String); 2] = [("short entries (about 24 bytes)", String::new()), ("long entries (about 124 bytes)", "x".repeat(100))];
    println!("{} collections of one size in a database, flushed and compacted; microseconds per command, median (99th percentile) of 1,000 samples (200 for the whole read);", COLLECTIONS);
    println!("an addition is followed by its removal, which is not timed; bytes: table files after the full compaction, per collection");
    for (pad_name, pad) in &pads {
        for kind in KINDS {
            println!();
            println!("{}, {}", kind.name(), pad_name);
            header(&["entries", "encoding", "add one", "read one or ten", "read all", "bytes per collection", "inline record bytes"]);
            for &size in &sizes {
                for (encoding, (entries, bytes)) in [("inline", EVERYTHING_INLINE), ("per element", NOTHING_INLINE)] {
                    let setup = Setup { entries, bytes, ..Setup::format2("", Format2Tuning::default()) };
                    let bench = open(setup);
                    for i in 0..COLLECTIONS {
                        bench.storage.set(&format!("c:{:04}", i), whole(kind, size, &format!("{}{}", tag(i), pad))).await.unwrap();
                    }
                    bench.flush().await;
                    bench.storage.compact();
                    let per_collection = bench.table_bytes() / COLLECTIONS as u64;
                    let record = match (encoding, rocksdb_value_len(&bench, "c:0000")) {
                        ("inline", Some(len)) => format!("{}", len),
                        _ => s("-"),
                    };
                    let mut rng = Lcg(size as u64);
                    // A collection: its key and what its entries end in.
                    let pick = |rng: &mut Lcg| {
                        let i = rng.below(COLLECTIONS);
                        (format!("c:{:04}", i), format!("{}{}", tag(i), pad))
                    };
                    let mut read_one = Samples::default();
                    let mut read_all = Samples::default();
                    let mut add_one = Samples::default();
                    for i in 0..1000 {
                        let (key, pad) = pick(&mut rng);
                        let at = rng.below(size);
                        let request = match kind {
                            Kind::Hash => Request::HGet { key, field: element(at) },
                            Kind::Set => Request::SIsMember { key, member: format!("{}{}", element(at), pad) },
                            Kind::Zset => Request::ZScore { key, member: format!("{}{}", element(at), pad) },
                            Kind::List => {
                                let start = rng.below(size.saturating_sub(10).max(1)) as i64;
                                Request::LRange { key, start, stop: start + 9 }
                            }
                            Kind::Stream => Request::XRange { key, start: format!("{}", 1 + at), end: s("+"), count: Some(10) },
                        };
                        read_one.add(bench.timed(request).await);
                        if i % 5 == 0 {
                            let (key, _) = pick(&mut rng);
                            let request = match kind {
                                Kind::Hash => Request::HGetAll { key },
                                Kind::Set => Request::SMembers { key },
                                Kind::Zset => Request::ZRange { key, start: 0, stop: -1, with_scores: false },
                                Kind::List => Request::LRange { key, start: 0, stop: -1 },
                                Kind::Stream => Request::XRange { key, start: s("-"), end: s("+"), count: None },
                            };
                            read_all.add(bench.timed(request).await);
                        }
                    }
                    for i in 0..1000 {
                        let (key, pad) = pick(&mut rng);
                        let fresh = format!("new-{:08}{}", i, pad);
                        let request = match kind {
                            Kind::Hash => Request::HSet { key, field: format!("new-{:08}", i), value: format!("value-{:08}{}", i, pad) },
                            Kind::Set => Request::SAdd { key, members: vec![fresh] },
                            Kind::Zset => Request::ZAdd { key, members: vec![(0.5, fresh)] },
                            Kind::List => Request::RPush { key, values: vec![fresh] },
                            // A stream cannot give an entry back; a few
                            // hundred more entries over 200 streams change
                            // little.
                            Kind::Stream => Request::XAdd { key, id: s("*"), fields: vec![(s("f"), format!("value-{:08}{}", i, pad))] },
                        };
                        let undo = undo_of(&request);
                        add_one.add(bench.timed(request).await);
                        if let Some(undo) = undo {
                            bench.run(undo).await;
                        }
                    }
                    row(&[format!("{}", size), s(encoding), add_one.cell(), read_one.cell(), read_all.cell(), format!("{}", per_collection), record]);
                }
            }
        }
    }
}

/// Length of the record stored at a user key, read behind the engine.
fn rocksdb_value_len(bench: &Bench, key: &str) -> Option<usize> {
    // The compatibility path materialises the value; the header record
    // itself is what an inline collection costs to rewrite. It is read
    // from a checkpoint-free second handle: a read-only open.
    let db = rocksdb::DB::open_for_read_only(&rocksdb::Options::default(), &bench.path, false).ok()?;
    db.get(key.as_bytes()).ok().flatten().map(|value| value.len())
}

/// The nine threshold settings on one workload over collections of every
/// type whose sizes run from 4 to 2,000 entries.
#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn threshold_sweep() {
    const ROUNDS: usize = 3;
    const COMMANDS: usize = 30_000;
    let scale = scale();
    let per_kind = ((400.0 * scale) as usize).max(10);
    // Sizes spread evenly on a logarithmic scale; every third collection
    // has long entries.
    let mut rng = Lcg(11);
    let mut collections = Vec::new();
    for kind in KINDS {
        for i in 0..per_kind {
            let exponent = 2.0 + 9.0 * (rng.below(10_000) as f64 / 10_000.0);
            let size = (2f64.powf(exponent) as usize).clamp(4, 2000);
            let long = if i % 3 == 0 { "x".repeat(100) } else { String::new() };
            let pad = format!("{}{}", tag(collections.len()), long);
            collections.push((Collection { kind, key: format!("{}:{:05}", kind.name(), i), size }, pad));
        }
    }
    let entries: usize = collections.iter().map(|(collection, _)| collection.size).sum();
    println!("{} collections of 4 to 2,000 entries ({} entries in all), a third of them with entries about 100 bytes longer;", collections.len(), entries);
    println!("workload: {} commands on collections picked at random: 40% read one entry, 30% add one entry and remove it again (both timed), 20% read ten, 10% read all;", COMMANDS);
    println!("nanoseconds per command, median of {} rounds (least..greatest); table bytes after a full compaction", ROUNDS);
    let mut setups = Vec::new();
    for entries in [32usize, 128, 512] {
        for bytes in [1024usize, 4096, 16 * 1024] {
            setups.push(Setup { entries, bytes, ..Setup::format2("", Format2Tuning::default()) });
        }
    }
    setups.push(Setup { entries: usize::MAX, bytes: usize::MAX, ..Setup::format2("all inline", Format2Tuning::default()) });
    setups.push(Setup { entries: 0, bytes: 0, ..Setup::format2("all per element", Format2Tuning::default()) });
    setups.push(Setup::format1());
    let mut benches = Vec::new();
    let mut sizes = Vec::new();
    for setup in &setups {
        let bench = open(*setup);
        for (collection, pad) in &collections {
            bench.storage.set(&collection.key, whole(collection.kind, collection.size, pad)).await.unwrap();
        }
        bench.flush().await;
        bench.storage.compact();
        let per_element = bench.storage.check().unwrap().map(|report| report.per_element_collections).unwrap_or(0);
        sizes.push((bench.table_bytes(), per_element));
        benches.push(bench);
    }
    let mut times: Vec<Vec<f64>> = vec![Vec::new(); setups.len()];
    let mut by_kind: Vec<Vec<Samples>> = vec![vec![Samples::default(); 4]; setups.len()];
    for round in 0..=ROUNDS {
        let mut order: Vec<usize> = (0..setups.len()).collect();
        if round % 2 == 1 {
            order.reverse();
        }
        for index in order {
            let bench = &benches[index];
            let mut rng = Lcg(500 + round as u64);
            let mut total = 0u64;
            for i in 0..COMMANDS {
                let (collection, pad) = &collections[rng.below(collections.len())];
                let key = collection.key.clone();
                let at = rng.below(collection.size);
                let choice = rng.below(10);
                let request = match (choice, collection.kind) {
                    (0..=3, Kind::Hash) => Request::HGet { key, field: element(at) },
                    (0..=3, Kind::Set) => Request::SIsMember { key, member: format!("{}{}", element(at), pad) },
                    (0..=3, Kind::Zset) => Request::ZScore { key, member: format!("{}{}", element(at), pad) },
                    (0..=3, Kind::List) => Request::LRange { key, start: at as i64, stop: at as i64 },
                    (0..=3, Kind::Stream) => Request::XRange { key, start: format!("{}", 1 + at), end: s("+"), count: Some(1) },
                    (4..=6, Kind::Hash) => Request::HSet { key, field: format!("new-{:08}", i), value: format!("value{}", pad) },
                    (4..=6, Kind::Set) => Request::SAdd { key, members: vec![format!("new-{:08}{}", i, pad)] },
                    (4..=6, Kind::Zset) => Request::ZAdd { key, members: vec![(0.5, format!("new-{:08}{}", i, pad))] },
                    (4..=6, Kind::List) => Request::RPush { key, values: vec![format!("new-{:08}{}", i, pad)] },
                    // A stream cannot give an entry back: read one instead.
                    (4..=6, Kind::Stream) => Request::XRange { key, start: format!("{}", 1 + at), end: s("+"), count: Some(1) },
                    (7..=8, Kind::Hash) => Request::HScan { key, cursor: diskdb::scan::cursor_after(element(at).as_bytes()), count: Some(10), pattern: None },
                    (7..=8, Kind::Set) => Request::SScan { key, cursor: diskdb::scan::cursor_after(element(at).as_bytes()), count: Some(10), pattern: None },
                    (7..=8, Kind::Zset) => Request::ZRange { key, start: 0, stop: 9, with_scores: false },
                    (7..=8, Kind::List) => Request::LRange { key, start: at as i64, stop: at as i64 + 9 },
                    (7..=8, Kind::Stream) => Request::XRange { key, start: format!("{}", 1 + at), end: s("+"), count: Some(10) },
                    (_, Kind::Hash) => Request::HGetAll { key },
                    (_, Kind::Set) => Request::SMembers { key },
                    (_, Kind::Zset) => Request::ZRange { key, start: 0, stop: -1, with_scores: false },
                    (_, Kind::List) => Request::LRange { key, start: 0, stop: -1 },
                    (_, Kind::Stream) => Request::XRange { key, start: s("-"), end: s("+"), count: None },
                };
                let class = match choice {
                    0..=3 => 0,
                    4..=6 => 1,
                    7..=8 => 2,
                    _ => 3,
                };
                let undo = undo_of(&request);
                let mut nanos = bench.timed(request).await;
                if let Some(undo) = undo {
                    nanos += bench.timed(undo).await;
                }
                total += nanos;
                if round > 0 {
                    by_kind[index][class].add(nanos);
                }
            }
            if round > 0 {
                times[index].push(total as f64 / COMMANDS as f64);
            }
        }
    }
    header(&[
        "max entries",
        "max bytes",
        "ns per command",
        "read one, µs",
        "add and remove one, µs",
        "read ten, µs",
        "read all, µs",
        "per-element collections",
        "table bytes",
    ]);
    for (index, setup) in setups.iter().enumerate() {
        let (entries, bytes) = match setup.name {
            "" => (format!("{}", setup.entries), format!("{}", setup.bytes)),
            name => (s(name), s("")),
        };
        let mut line = vec![entries, bytes, spread_cell(&times[index])];
        line.extend(by_kind[index].iter().map(|cell| cell.cell()));
        line.push(format!("{}", sizes[index].1));
        line.push(format!("{}", sizes[index].0));
        row(&line);
    }
}

/// The flush after a number of removed collections
/// (`Format2Tuning::teardown_flush_limit`), at several limits, on the two
/// scenarios of `teardown_tombstones`. Limit 0 is that benchmark's
/// "no settings" half.
#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn teardown_flush_limit() {
    let count = churn_count();
    report_resources("teardown_flush_limit");
    println!("{} sets of {} members; microseconds per command, median (99th percentile), then the worst", count, CHURN_MEMBERS);
    for scenario in ["each set created and deleted before the next", "all sets made first and compacted, then deleted one after the other"] {
        println!();
        println!("{}", scenario);
        header(&[
            "limit",
            "seconds for all the deletes and the reads between them",
            "DEL",
            "GET straight after the DEL",
            "worst such GET",
            "HGET after that",
            "flushes asked for",
            "table files per level at the end",
            "then: GET hit",
            "GET miss",
            "HGETALL of 300",
        ]);
        for limit in [500u32, 2000, 8000, 32000] {
            let tuning = Format2Tuning { teardown_flush_limit: limit, ..Format2Tuning::default() };
            let bench = open(Setup::format2("", tuning));
            tombstone_base(&bench).await;
            let together = scenario.starts_with("each");
            if !together {
                for i in 0..count {
                    bench.run(Request::SAdd { key: format!("churn:{:07}", i), members: churn_members() }).await;
                }
                bench.flush().await;
                bench.storage.compact();
            }
            let mut delete = Samples::default();
            let mut read_after = Samples::default();
            let mut hget_after = Samples::default();
            let mut rng = Lcg(1);
            let mut seconds = 0.0;
            for i in 0..count {
                let key = format!("churn:{:07}", i);
                if together {
                    bench.run(Request::SAdd { key: key.clone(), members: churn_members() }).await;
                }
                let start = Instant::now();
                delete.add(bench.timed(Request::Del { keys: vec![key] }).await);
                read_after.add(bench.timed(Request::Get { key: string_key(rng.below(100_000)) }).await);
                let hash = format!("probe:{:03}", rng.below(PROBE_HASHES));
                hget_after.add(bench.timed(Request::HGet { key: hash, field: element(rng.below(PROBE_FIELDS)) }).await);
                seconds += start.elapsed().as_secs_f64();
            }
            let flushes = bench.storage.format2_counters().unwrap().teardown_flushes;
            let files = levels(&bench);
            let mut serial = 0;
            let after = probe(&bench, &mut serial).await;
            row(&[
                format!("{}", limit),
                format!("{:.1}", seconds),
                delete.cell(),
                read_after.cell(),
                micros(read_after.quantile(1.0)),
                hget_after.cell(),
                format!("{}", flushes),
                files,
                after[0].cell(),
                after[1].cell(),
                after[3].cell(),
            ]);
        }
    }
}

/// The case the prefix filters are for: collections that are not in the
/// newer table files, nor in the memtable. `settings_on_a_mixed_database`
/// spreads every collection over every file, where a prefix filter can
/// rule nothing out.
#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn settings_on_cold_collections() {
    const ROUNDS: usize = 3;
    const STRINGS: usize = 50_000;
    let mut collections = Vec::new();
    for kind in KINDS {
        for i in 0..400 {
            collections.push(Collection { kind, key: format!("{}:medium:{:05}", kind.name(), i), size: 130 + (i * 7) % 371 });
        }
        for i in 0..2 {
            collections.push(Collection { kind, key: format!("{}:large:{:05}", kind.name(), i), size: 5000 });
        }
    }
    let mut setups = settings();
    setups.insert(1, Setup::format2("no settings, a second database", NONE));
    println!("{} strings and {} collections of 130 to 500 entries (and two of 5,000 of each type), compacted into one level;", STRINGS, collections.len());
    println!("above them three table files that hold other strings and other collections. Each cell: median (99th percentile) microseconds per command over {} rounds", ROUNDS);
    let mut benches = Vec::new();
    for setup in &setups {
        let bench = open(*setup);
        let mut rng = Lcg(9);
        for i in 0..STRINGS {
            bench.run(Request::Set { key: string_key(i), value: noise(&mut rng, 20 + i % 180) }).await;
        }
        for collection in &collections {
            add_elements(&bench, collection, 0, collection.size).await;
        }
        bench.flush().await;
        bench.storage.compact();
        for layer in 0..3 {
            for i in 0..30_000 {
                bench.run(Request::Set { key: format!("later:{}:{:08}", layer, i), value: noise(&mut rng, 60) }).await;
            }
            for i in 0..100 {
                let later = Collection { kind: KINDS[i % 5], key: format!("later:{}:collection:{:05}", layer, i), size: 300 };
                add_elements(&bench, &later, 0, 300).await;
            }
            bench.flush().await;
        }
        settle(&bench);
        benches.push(bench);
    }
    let reads = read_workloads(&collections, STRINGS);
    for state in ["everything in table files", "the same under a memtable holding other keys"] {
        if state.starts_with("the same") {
            for bench in &benches {
                let mut rng = Lcg(77);
                for i in 0..30_000 {
                    bench.run(Request::Set { key: format!("memtable:{:08}", i), value: noise(&mut rng, 60) }).await;
                }
                for i in 0..100 {
                    let later = Collection { kind: KINDS[i % 5], key: format!("memtable:collection:{:05}", i), size: 300 };
                    add_elements(bench, &later, 0, 300).await;
                }
            }
        }
        let mut cells: Vec<Vec<Samples>> = vec![vec![Samples::default(); reads.len()]; setups.len()];
        for round in 0..=ROUNDS {
            let mut order: Vec<usize> = (0..setups.len()).collect();
            if round % 2 == 1 {
                order.reverse();
            }
            for index in order {
                let mut scratch = vec![Samples::default(); reads.len()];
                let into = if round == 0 { &mut scratch } else { &mut cells[index] };
                run_workloads(&benches[index], &reads, round as u64, into).await;
            }
        }
        print_workloads(&format!("reads, {}", state), &setups, &reads, &cells);
    }
    println!();
    header(&["setup", "table files per level (L0/L1/...)", "table bytes"]);
    for (setup, bench) in setups.iter().zip(&benches) {
        row(&[s(setup.name), levels(bench), format!("{}", bench.table_bytes())]);
    }
}

/// How large the memtable's bloom filter should be: the fraction of the
/// write buffer it takes (`memtable_prefix_bloom_ratio`), at the level of
/// RocksDB. 200,000 keys in a compacted table file, then 300,000 other
/// keys in the memtable (about half of what a 64 MiB write buffer holds).
#[test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
fn memtable_filter_size() {
    const PASSES: usize = 9;
    const READS: usize = 20_000;
    println!("nanoseconds per key, median of {} passes (least..greatest); every pass writes 20,000 new keys, in batches of 200 and one by one", PASSES);
    header(&[
        "fraction of the write buffer",
        "filter bytes (64 MiB write buffer)",
        "read a key that is in the table file",
        "read a key that is nowhere",
        "read a key that is in the memtable",
        "write 200 new keys in one batch, per key",
        "write one new key",
        "write the 200 element keys of a new collection in one batch, per key",
    ]);
    for ratio in [0.0, 0.005, 0.01, 0.02, 0.05, 0.1, 0.25] {
        let dir = TempDir::new().unwrap();
        let mut opts = rocksdb::Options::default();
        opts.create_if_missing(true);
        opts.set_compression_type(rocksdb::DBCompressionType::Lz4);
        let mut table = rocksdb::BlockBasedOptions::default();
        table.set_bloom_filter(10.0, false);
        table.set_block_cache(&rocksdb::Cache::new_lru_cache(256 << 20));
        opts.set_block_based_table_factory(&table);
        if ratio > 0.0 {
            opts.set_memtable_prefix_bloom_ratio(ratio);
            opts.set_memtable_whole_key_filtering(true);
        }
        let db = rocksdb::DB::open(&opts, dir.path().join("db")).unwrap();
        let mut write = rocksdb::WriteOptions::default();
        write.disable_wal(true);
        let value = [b'v'; 40];
        for chunk in (0..200_000usize).collect::<Vec<_>>().chunks(1000) {
            let mut batch = rocksdb::WriteBatch::default();
            for i in chunk {
                batch.put(format!("table:{:08}", i), value);
            }
            db.write_opt(batch, &write).unwrap();
        }
        db.flush().unwrap();
        db.compact_range::<&[u8], &[u8]>(None, None);
        for chunk in (0..300_000usize).collect::<Vec<_>>().chunks(1000) {
            let mut batch = rocksdb::WriteBatch::default();
            for i in chunk {
                batch.put(format!("memtable:{:08}", i), value);
            }
            db.write_opt(batch, &write).unwrap();
        }
        let mut rng = Lcg(5);
        let mut times: Vec<Vec<f64>> = vec![Vec::new(); 6];
        let mut next = 0usize;
        let mut cid = 1u64 << 40;
        for pass in 0..=PASSES {
            let mut measured = [0f64; 6];
            let start = Instant::now();
            for _ in 0..READS {
                std::hint::black_box(db.get_pinned(format!("table:{:08}", rng.below(200_000))).unwrap());
            }
            measured[0] = start.elapsed().as_nanos() as f64 / READS as f64;
            let start = Instant::now();
            for _ in 0..READS {
                std::hint::black_box(db.get_pinned(format!("nowhere:{:08}", rng.below(200_000))).unwrap());
            }
            measured[1] = start.elapsed().as_nanos() as f64 / READS as f64;
            let start = Instant::now();
            for _ in 0..READS {
                std::hint::black_box(db.get_pinned(format!("memtable:{:08}", rng.below(300_000))).unwrap());
            }
            measured[2] = start.elapsed().as_nanos() as f64 / READS as f64;
            let start = Instant::now();
            for _ in 0..50 {
                let mut batch = rocksdb::WriteBatch::default();
                for _ in 0..200 {
                    next += 1;
                    batch.put(format!("new:{:012}", rng.next() * 1000 + (next % 1000) as u64), value);
                }
                db.write_opt(batch, &write).unwrap();
            }
            measured[3] = start.elapsed().as_nanos() as f64 / 10_000.0;
            let start = Instant::now();
            for _ in 0..10_000 {
                next += 1;
                db.put_opt(format!("new:{:012}", rng.next() * 1000 + (next % 1000) as u64), value, &write).unwrap();
            }
            measured[4] = start.elapsed().as_nanos() as f64 / 10_000.0;
            let start = Instant::now();
            for _ in 0..250 {
                cid += 1;
                let mut batch = rocksdb::WriteBatch::default();
                for i in 0..200 {
                    batch.put(keys::element_key(cid, keys::PART_MAIN, format!("member-{:08}", i).as_bytes()), b"");
                }
                db.write_opt(batch, &write).unwrap();
            }
            measured[5] = start.elapsed().as_nanos() as f64 / 50_000.0;
            if pass > 0 {
                for (index, nanos) in measured.iter().enumerate() {
                    times[index].push(*nanos);
                }
            }
        }
        let mut line = vec![format!("{}", ratio), format!("{}", (ratio * (64u64 << 20) as f64) as u64)];
        line.extend(times.iter().map(|values| spread_cell(values)));
        row(&line);
    }
}

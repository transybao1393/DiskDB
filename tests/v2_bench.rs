//! Storage format 1 against storage format 2 on the same workload: time per
//! command and size on disk. Not part of the default test run:
//!
//! ```bash
//! cargo test --offline --release --test v2_bench -- --ignored --nocapture
//! ```
//!
//! Commands go straight to `CommandExecutor::execute` as `Request` values:
//! no socket and no parsing, so what is timed is the executor and the
//! storage format. The databases use `SyncMode::No`, so no sync and no
//! background flusher is in the timings. Each run uses keys of its own,
//! the two formats alternate which goes first, and the median over the runs
//! is reported.

use diskdb::commands::CommandExecutor;
use diskdb::config::SyncMode;
use diskdb::data_types::DataType;
use diskdb::protocol::{Request, Response};
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::Storage;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tempfile::TempDir;

const RUNS: usize = 9;
const FORMATS: [u32; 2] = [1, 2];

struct Bench {
    storage: Arc<RocksDBStorage>,
    executor: CommandExecutor,
    _dir: TempDir,
}

fn open(format: u32) -> Bench {
    let dir = TempDir::new().unwrap();
    let options = StorageOptions { new_database_format: format, sync_mode: SyncMode::No, ..StorageOptions::default() };
    let storage = Arc::new(RocksDBStorage::with_options(dir.path().join("db"), &options).unwrap());
    assert_eq!(storage.format().format_version, format);
    assert_eq!(storage.command_engine().is_some(), format == 2);
    let executor = CommandExecutor::new(storage.clone());
    Bench { storage, executor, _dir: dir }
}

async fn run(bench: &Bench, request: Request) {
    std::hint::black_box(bench.executor.execute(request).await.unwrap());
}

/// Nanoseconds per command for `count` commands made by `request`.
async fn time(bench: &Bench, count: usize, request: impl Fn(usize) -> Request) -> f64 {
    let start = Instant::now();
    for i in 0..count {
        run(bench, request(i)).await;
    }
    start.elapsed().as_nanos() as f64 / count as f64
}

const STRING_KEYS: usize = 1_000;
const STRING_COMMANDS: usize = 40_000;
const COLLECTIONS: usize = 100;
const ELEMENTS: usize = 100;

/// One run of every workload. Returns nanoseconds per command, in the order
/// of [`WORKLOADS`].
async fn workloads(bench: &Bench, run_index: usize) -> [f64; 6] {
    // Small strings: alternate SET and GET over 1,000 keys.
    let set = time(bench, STRING_COMMANDS, |i| Request::Set {
        key: format!("s{}:{}", run_index, i % STRING_KEYS),
        value: format!("value-{:08}", i),
    })
    .await;
    let get = time(bench, STRING_COMMANDS, |i| Request::Get { key: format!("s{}:{}", run_index, i % STRING_KEYS) }).await;

    // Hashes grown one field at a time to 100 fields, then read by field.
    let hset = time(bench, COLLECTIONS * ELEMENTS, |i| Request::HSet {
        key: format!("h{}:{}", run_index, i % COLLECTIONS),
        field: format!("field{:03}", i / COLLECTIONS),
        value: format!("value-{:08}", i),
    })
    .await;
    let hget = time(bench, COLLECTIONS * ELEMENTS, |i| Request::HGet {
        key: format!("h{}:{}", run_index, i % COLLECTIONS),
        field: format!("field{:03}", (i / COLLECTIONS * 37) % ELEMENTS),
    })
    .await;

    // Lists grown one item at a time to 100 items, then read whole.
    let rpush = time(bench, COLLECTIONS * ELEMENTS, |i| Request::RPush {
        key: format!("l{}:{}", run_index, i % COLLECTIONS),
        values: vec![format!("item-{:08}", i)],
    })
    .await;
    let lrange = time(bench, COLLECTIONS * 20, |i| Request::LRange {
        key: format!("l{}:{}", run_index, i % COLLECTIONS),
        start: 0,
        stop: -1,
    })
    .await;
    [set, get, hset, hget, rpush, lrange]
}

const WORKLOADS: [&str; 6] = [
    "SET   small string, 1,000 keys",
    "GET   small string, 1,000 keys",
    "HSET  one field, hash growing 0 -> 100",
    "HGET  one field of a 100-field hash",
    "RPUSH one item, list growing 0 -> 100",
    "LRANGE 0 -1 of a 100-item list",
];

fn median(mut values: Vec<f64>) -> (f64, f64, f64) {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (values[values.len() / 2], values[0], values[values.len() - 1])
}

#[tokio::test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
async fn format1_against_format2_speed() {
    let benches = [open(1), open(2)];
    // Warm up both.
    for bench in &benches {
        workloads(bench, usize::MAX).await;
    }
    let mut results: [[Vec<f64>; 6]; 2] = Default::default();
    for run_index in 0..RUNS {
        for step in 0..2 {
            let which = (run_index + step) % 2;
            let timings = workloads(&benches[which], run_index).await;
            for (workload, nanos) in timings.into_iter().enumerate() {
                results[which][workload].push(nanos);
            }
        }
    }

    println!(
        "build: {}; {} runs; one task; SyncMode::No; Request values straight to CommandExecutor::execute",
        if cfg!(debug_assertions) { "debug (use --release for real numbers)" } else { "release" },
        RUNS,
    );
    println!("{:<40} {:>22} {:>22} {:>8}", "workload (median ns/command; min..max)", "format 1", "format 2", "f2/f1");
    for (workload, name) in WORKLOADS.iter().enumerate() {
        let (one, one_min, one_max) = median(results[0][workload].clone());
        let (two, two_min, two_max) = median(results[1][workload].clone());
        println!(
            "{:<40} {:>22} {:>22} {:>8.2}",
            name,
            format!("{:.0} ({:.0}..{:.0})", one, one_min, one_max),
            format!("{:.0} ({:.0}..{:.0})", two, two_min, two_max),
            two / one,
        );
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

/// Bytes of keys and values as stored, before RocksDB compresses them.
fn logical_bytes(path: &Path) -> (usize, u64) {
    let db = rocksdb::DB::open_default(path).unwrap();
    let mut records = 0;
    let mut bytes = 0;
    for entry in db.iterator(rocksdb::IteratorMode::Start) {
        let (key, value) = entry.unwrap();
        records += 1;
        bytes += (key.len() + value.len()) as u64;
    }
    (records, bytes)
}

type Fill = fn(usize) -> Vec<Request>;

/// The same data written to a database of each format, flushed and
/// compacted to one level, then measured. Each data set gets a database of
/// its own, so the sizes are not mixed.
#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn format1_against_format2_size_on_disk() {
    let datasets: [(&str, usize, Fill); 5] = [
        ("100,000 small strings", 100_000, |i| {
            vec![Request::Set { key: format!("user:{:07}", i), value: format!("value-{:08}", i) }]
        }),
        ("2,000 hashes of 100 fields", 2_000, |i| {
            (0..100)
                .map(|field| Request::HSet {
                    key: format!("hash:{:05}", i),
                    field: format!("field{:03}", field),
                    value: format!("value-{:08}", i * 100 + field),
                })
                .collect()
        }),
        ("2,000 lists of 100 items", 2_000, |i| {
            vec![Request::RPush {
                key: format!("list:{:05}", i),
                values: (0..100).map(|item| format!("item-{:08}", i * 100 + item)).collect(),
            }]
        }),
        ("2,000 sets of 100 members", 2_000, |i| {
            vec![Request::SAdd {
                key: format!("set:{:05}", i),
                members: (0..100).map(|member| format!("member-{:08}", i * 100 + member)).collect(),
            }]
        }),
        ("2,000 sorted sets of 100 members", 2_000, |i| {
            vec![Request::ZAdd {
                key: format!("zset:{:05}", i),
                members: (0..100).map(|member| ((i * 7 + member) as f64 * 0.5, format!("member-{:08}", i * 100 + member))).collect(),
            }]
        }),
    ];

    println!("bytes. logical: keys + values as stored, before compression. flushed: table files after Storage::flush.");
    println!("compacted: table files after a full compaction (LZ4, 10-bit bloom filter, as the server opens them).");
    println!("{:<34} {:>7} {:>12} {:>12} {:>12}", "data set", "format", "logical", "flushed", "compacted");
    for (name, count, fill) in datasets {
        let mut rows = Vec::new();
        for format in FORMATS {
            let bench = open(format);
            for i in 0..count {
                for request in fill(i) {
                    run(&bench, request).await;
                }
            }
            bench.storage.flush().await.unwrap();
            let path = bench._dir.path().join("db");
            let Bench { storage, executor, _dir } = bench;
            drop(executor);
            drop(storage);
            let flushed = table_bytes(&path);
            // Compact everything into one sorted run, so that overwritten
            // versions are gone and both formats are in the same state.
            {
                let mut options = rocksdb::Options::default();
                options.set_compression_type(rocksdb::DBCompressionType::Lz4);
                let mut table = rocksdb::BlockBasedOptions::default();
                table.set_bloom_filter(10.0, false);
                options.set_block_based_table_factory(&table);
                let db = rocksdb::DB::open(&options, &path).unwrap();
                db.compact_range::<&[u8], &[u8]>(None, None);
            }
            let (records, logical) = logical_bytes(&path);
            let compacted = table_bytes(&path);
            println!("{:<34} {:>7} {:>12} {:>12} {:>12}   ({} records)", name, format, logical, flushed, compacted, records);
            rows.push((logical, flushed, compacted));
            drop(_dir);
        }
        println!(
            "{:<34} {:>7} {:>12.2} {:>12.2} {:>12.2}",
            "",
            "f2/f1",
            rows[1].0 as f64 / rows[0].0 as f64,
            rows[1].1 as f64 / rows[0].1 as f64,
            rows[1].2 as f64 / rows[0].2 as f64
        );
    }
}

// ---------------------------------------------------------------------------
// One collection, by size
// ---------------------------------------------------------------------------

const SIZES: [usize; 4] = [100, 1_000, 10_000, 100_000];
/// Rounds per cell. The formats alternate which goes first.
const ROUNDS: usize = 3;

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Hash,
    Set,
}

fn field(i: usize) -> String {
    format!("field{:06}", i)
}

fn member(i: usize) -> String {
    format!("member-{:08}", i)
}

/// A database of `format` holding one collection of `size` entries under
/// the key `c`, flushed. Returns it with the bytes of its table files.
///
/// The collection is stored whole through `Storage::set`, which both
/// formats have: building a 100,000-entry collection one command at a time
/// would take format 1 hours, since each command rewrites all of it.
async fn one_collection(format: u32, shape: Shape, size: usize) -> (Bench, u64) {
    let bench = open(format);
    let value = match shape {
        Shape::Hash => DataType::Hash((0..size).map(|i| (field(i), format!("value-{:08}", i))).collect::<HashMap<_, _>>()),
        Shape::Set => DataType::Set((0..size).map(member).collect::<HashSet<_>>()),
    };
    bench.storage.set("c", value).await.unwrap();
    bench.storage.flush().await.unwrap();
    let bytes = table_bytes(&bench._dir.path().join("db"));
    (bench, bytes)
}

/// Nanoseconds of each of `samples` commands made by `request`. `undo`
/// makes a command that is run after each one and not timed.
async fn samples(
    bench: &Bench,
    samples: usize,
    request: impl Fn(usize) -> Request,
    undo: Option<&dyn Fn(usize) -> Request>,
    expect: impl Fn(&Response) -> bool,
) -> Vec<f64> {
    let mut nanos = Vec::with_capacity(samples);
    for i in 0..samples {
        let request = request(i);
        let start = Instant::now();
        let reply = bench.executor.execute(request).await.unwrap();
        nanos.push(start.elapsed().as_nanos() as f64);
        assert!(expect(&reply), "unexpected reply {:?}", reply);
        std::hint::black_box(reply);
        if let Some(undo) = undo {
            run(bench, undo(i)).await;
        }
    }
    nanos
}

/// Samples per round for a collection of `size` entries: of the commands
/// that touch one entry, and of the ones that read all. Format 1 rewrites
/// the whole value for every change and decodes it for every read, so
/// large sizes get fewer samples.
fn sample_counts(size: usize) -> (usize, usize) {
    match size {
        0..=1_000 => (2_000, 300),
        1_001..=10_000 => (400, 60),
        _ => (60, 12),
    }
}

/// One round of the two timed reads of one collection: one entry that is
/// there, and all of them.
async fn read_round(bench: &Bench, shape: Shape, size: usize, round: usize) -> [Vec<f64>; 2] {
    let key = || "c".to_string();
    let (points, wholes) = sample_counts(size);
    let existing = move |i: usize| (i * 7919 + round * 31) % size;
    match shape {
        Shape::Hash => [
            samples(bench, points, |i| Request::HGet { key: key(), field: field(existing(i)) }, None, |reply| {
                matches!(reply, Response::String(Some(_)))
            })
            .await,
            samples(bench, wholes, |_| Request::HGetAll { key: key() }, None, |reply| {
                matches!(reply, Response::Array(items) if items.len() == 2 * size)
            })
            .await,
        ],
        Shape::Set => [
            samples(bench, points, |i| Request::SIsMember { key: key(), member: member(existing(i)) }, None, |reply| {
                *reply == Response::Integer(1)
            })
            .await,
            samples(bench, wholes, |_| Request::SMembers { key: key() }, None, |reply| {
                matches!(reply, Response::Array(items) if items.len() == size)
            })
            .await,
        ],
    }
}

/// One round of timed additions to one collection: each adds one entry
/// that is not there, and is followed by its removal, which is not timed,
/// so that the size stays what the row says.
async fn add_round(bench: &Bench, shape: Shape, size: usize, round: usize) -> Vec<f64> {
    let key = || "c".to_string();
    let (points, _) = sample_counts(size);
    let new = move |i: usize| size + round * 1_000_000 + i;
    let one = |reply: &Response| *reply == Response::Integer(1);
    match shape {
        Shape::Hash => {
            samples(
                bench,
                points,
                |i| Request::HSet { key: key(), field: field(new(i)), value: format!("value-{:08}", i) },
                Some(&|i| Request::HDel { key: key(), fields: vec![field(new(i))] }),
                one,
            )
            .await
        }
        Shape::Set => {
            samples(
                bench,
                points,
                |i| Request::SAdd { key: key(), members: vec![member(new(i))] },
                Some(&|i| Request::SRem { key: key(), members: vec![member(new(i))] }),
                one,
            )
            .await
        }
    }
}

fn micros(nanos: f64) -> String {
    format!("{:.1}", nanos / 1000.0)
}

/// One hash and one set of each size in each format: the time to add one
/// entry, to read one entry and to read the whole collection, and the size
/// of the table files after a flush.
///
/// Each cell is the median over every sample of three rounds, each command
/// timed on its own. The formats alternate which goes first in a round.
///
/// Format 2 stores a collection of 100 entries inline (one record, as
/// format 1 does) and the larger ones as one record per entry.
#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn one_collection_by_size() {
    println!(
        "build: {}; one task; SyncMode::No; Request values straight to CommandExecutor::execute; median microseconds per command",
        if cfg!(debug_assertions) { "debug (use --release for real numbers)" } else { "release" },
    );
    println!(
        "{:<6} {:>8} {:>7} {:>12} {:>12} {:>12} {:>14}",
        "type", "entries", "format", "add one", "read one", "read all", "flushed bytes"
    );
    for shape in [Shape::Hash, Shape::Set] {
        for size in SIZES {
            let mut benches = Vec::new();
            for format in FORMATS {
                benches.push(one_collection(format, shape, size).await);
            }
            // All the reads first, on the collection as it was flushed:
            // the additions that follow leave deletion markers behind,
            // which a scan of a per-element collection has to step over.
            // The first round of each is a warm-up and is discarded.
            let mut timings: [[Vec<f64>; 3]; 2] = Default::default();
            for round in 0..=ROUNDS {
                for step in 0..2 {
                    let which = (round + step) % 2;
                    let [one, all] = read_round(&benches[which].0, shape, size, round).await;
                    if round > 0 {
                        timings[which][1].extend(one);
                        timings[which][2].extend(all);
                    }
                }
            }
            for round in 0..=ROUNDS {
                for step in 0..2 {
                    let which = (round + step) % 2;
                    let added = add_round(&benches[which].0, shape, size, round).await;
                    if round > 0 {
                        timings[which][0].extend(added);
                    }
                }
            }
            let medians: Vec<[f64; 3]> =
                timings.iter().map(|format| [0, 1, 2].map(|operation| median(format[operation].clone()).0)).collect();
            for (which, format) in FORMATS.iter().enumerate() {
                println!(
                    "{:<6} {:>8} {:>7} {:>12} {:>12} {:>12} {:>14}",
                    if shape == Shape::Hash { "hash" } else { "set" },
                    size,
                    format,
                    micros(medians[which][0]),
                    micros(medians[which][1]),
                    micros(medians[which][2]),
                    benches[which].1,
                );
            }
            println!(
                "{:<6} {:>8} {:>7} {:>12.4} {:>12.4} {:>12.4} {:>14.2}",
                "",
                "",
                "f2/f1",
                medians[1][0] / medians[0][0],
                medians[1][1] / medians[0][1],
                medians[1][2] / medians[0][2],
                benches[1].1 as f64 / benches[0].1 as f64,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// One list by size (Stage 2b). Separate from the hash and set measurement
// above; it uses that measurement's helpers and changes none of them.
// ---------------------------------------------------------------------------

fn list_item(i: usize) -> String {
    format!("item-{:08}", i)
}

/// A database of `format` holding one list of `size` items under the key
/// `c`, stored whole and flushed. Returns it with the bytes of its table
/// files.
async fn one_list(format: u32, size: usize) -> (Bench, u64) {
    let bench = open(format);
    bench.storage.set("c", DataType::List((0..size).map(list_item).collect())).await.unwrap();
    bench.storage.flush().await.unwrap();
    let bytes = table_bytes(&bench._dir.path().join("db"));
    (bench, bytes)
}

/// One round of the three timed reads of one list: its first ten items,
/// ten items in its middle, and all of it.
async fn list_read_round(bench: &Bench, size: usize) -> [Vec<f64>; 3] {
    let key = || "c".to_string();
    let (points, wholes) = sample_counts(size);
    let middle = (size / 2) as i64;
    let ten = |reply: &Response| matches!(reply, Response::Array(items) if items.len() == 10);
    [
        samples(bench, points, |_| Request::LRange { key: key(), start: 0, stop: 9 }, None, ten).await,
        samples(bench, points, |_| Request::LRange { key: key(), start: middle, stop: middle + 9 }, None, ten).await,
        samples(bench, wholes, |_| Request::LRange { key: key(), start: 0, stop: -1 }, None, |reply| {
            matches!(reply, Response::Array(items) if items.len() == size)
        })
        .await,
    ]
}

/// One round of timed pushes and one of timed pops on one list. Each push
/// (`RPUSH` of one item) is followed by an `RPOP` that is not timed, and
/// each pop (`LPOP`) by an `LPUSH` of the item it took, so that the list
/// stays what the row says.
async fn list_write_round(bench: &Bench, size: usize) -> [Vec<f64>; 2] {
    let key = || "c".to_string();
    let (points, _) = sample_counts(size);
    [
        samples(
            bench,
            points,
            |i| Request::RPush { key: key(), values: vec![list_item(size + i)] },
            Some(&|_| Request::RPop { key: key(), count: None }),
            |reply| *reply == Response::Integer(size as i64 + 1),
        )
        .await,
        samples(
            bench,
            points,
            |_| Request::LPop { key: key(), count: None },
            Some(&|_| Request::LPush { key: key(), values: vec![list_item(0)] }),
            |reply| *reply == Response::String(Some(list_item(0))),
        )
        .await,
    ]
}

/// One list of each size in each format: the time to push one item, to pop
/// one, to read the first ten items, ten in the middle and the whole list,
/// and the size of the table files after a flush.
///
/// The method is that of `one_collection_by_size`: each command is timed on
/// its own; a cell is the median over every sample of three rounds after a
/// discarded warm-up round; the formats alternate which goes first; all
/// the reads come before the writes.
///
/// Format 2 stores a list of 100 items inline (one record, as format 1
/// does) and the longer ones as one record per item.
#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn one_list_by_size() {
    println!(
        "build: {}; one task; SyncMode::No; Request values straight to CommandExecutor::execute; median microseconds per command",
        if cfg!(debug_assertions) { "debug (use --release for real numbers)" } else { "release" },
    );
    println!(
        "{:<6} {:>8} {:>7} {:>10} {:>10} {:>12} {:>12} {:>12} {:>14}",
        "type", "items", "format", "push one", "pop one", "LRANGE 0 9", "LRANGE mid", "LRANGE 0 -1", "flushed bytes"
    );
    for size in SIZES {
        let mut benches = Vec::new();
        for format in FORMATS {
            benches.push(one_list(format, size).await);
        }
        // Per format: push, pop, first ten, middle ten, all.
        let mut timings: [[Vec<f64>; 5]; 2] = Default::default();
        for round in 0..=ROUNDS {
            for step in 0..2 {
                let which = (round + step) % 2;
                let reads = list_read_round(&benches[which].0, size).await;
                if round > 0 {
                    for (operation, nanos) in reads.into_iter().enumerate() {
                        timings[which][2 + operation].extend(nanos);
                    }
                }
            }
        }
        for round in 0..=ROUNDS {
            for step in 0..2 {
                let which = (round + step) % 2;
                let writes = list_write_round(&benches[which].0, size).await;
                if round > 0 {
                    for (operation, nanos) in writes.into_iter().enumerate() {
                        timings[which][operation].extend(nanos);
                    }
                }
            }
        }
        let medians: Vec<[f64; 5]> =
            timings.iter().map(|format| [0, 1, 2, 3, 4].map(|operation| median(format[operation].clone()).0)).collect();
        for (which, format) in FORMATS.iter().enumerate() {
            println!(
                "{:<6} {:>8} {:>7} {:>10} {:>10} {:>12} {:>12} {:>12} {:>14}",
                "list",
                size,
                format,
                micros(medians[which][0]),
                micros(medians[which][1]),
                micros(medians[which][2]),
                micros(medians[which][3]),
                micros(medians[which][4]),
                benches[which].1,
            );
        }
        println!(
            "{:<6} {:>8} {:>7} {:>10.4} {:>10.4} {:>12.4} {:>12.4} {:>12.4} {:>14.2}",
            "",
            "",
            "f2/f1",
            medians[1][0] / medians[0][0],
            medians[1][1] / medians[0][1],
            medians[1][2] / medians[0][2],
            medians[1][3] / medians[0][3],
            medians[1][4] / medians[0][4],
            benches[1].1 as f64 / benches[0].1 as f64,
        );
    }
}

// ---------------------------------------------------------------------------
// One sorted set and one stream, by size (Stage 2c)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Ordered {
    SortedSet,
    Stream,
}

/// The score of member `i` of a sorted set of `size` members: the scores
/// are the numbers below `size` in an order that is not the members'.
fn score(i: usize, size: usize) -> f64 {
    ((i * 7919) % size) as f64
}

/// The value the benchmark starts from: a sorted set of `size` members
/// `member-00000000`.., or a stream of `size` entries with the IDs `1-0`..
/// and one field each.
fn ordered_value(shape: Ordered, size: usize) -> DataType {
    match shape {
        Ordered::SortedSet => {
            DataType::SortedSet((0..size).map(|i| (member(i), score(i, size))).collect::<std::collections::BTreeMap<_, _>>())
        }
        Ordered::Stream => DataType::Stream(
            (0..size)
                .map(|i| diskdb::data_types::StreamEntry {
                    id: format!("{}-0", i + 1),
                    timestamp: std::time::UNIX_EPOCH + std::time::Duration::from_millis(i as u64 + 1),
                    fields: vec![("field".to_string(), format!("value-{:08}", i))],
                })
                .collect(),
        ),
    }
}

/// A database of `format` holding one sorted set or stream of `size`
/// entries under the key `c`, stored whole and flushed, with the bytes of
/// its table files.
async fn one_ordered(format: u32, shape: Ordered, size: usize) -> (Bench, u64) {
    let bench = open(format);
    bench.storage.set("c", ordered_value(shape, size)).await.unwrap();
    bench.storage.flush().await.unwrap();
    let bytes = table_bytes(&bench._dir.path().join("db"));
    (bench, bytes)
}

const SORTED_SET_OPERATIONS: [&str; 5] = ["add one", "change score", "ZSCORE", "ZRANGE 0 9", "ZRANGE 0 -1"];
const STREAM_OPERATIONS: [&str; 3] = ["XADD *", "XRANGE mid 10", "XRANGE - +"];

/// One round of one timed operation (an index into the list of the
/// shape's operations) on one collection.
async fn ordered_round(bench: &Bench, shape: Ordered, size: usize, operation: usize, round: usize) -> Vec<f64> {
    let key = || "c".to_string();
    let (points, wholes) = sample_counts(size);
    let existing = move |i: usize| (i * 7919 + round * 31) % size;
    let new = move |i: usize| size + round * 1_000_000 + i;
    let strings = |count: usize| move |reply: &Response| matches!(reply, Response::Array(items) if items.len() == count);
    match (shape, operation) {
        // A member that is not there; its removal afterwards is not timed.
        (Ordered::SortedSet, 0) => {
            samples(
                bench,
                points,
                |i| Request::ZAdd { key: key(), members: vec![(i as f64 + 0.5, member(new(i)))] },
                Some(&|i| Request::ZRem { key: key(), members: vec![member(new(i))] }),
                |reply| *reply == Response::Integer(1),
            )
            .await
        }
        // A member that is there gets a score it never had.
        (Ordered::SortedSet, 1) => {
            samples(
                bench,
                points,
                |i| Request::ZAdd { key: key(), members: vec![((round * 1_000_000 + i) as f64 + 0.25, member(existing(i)))] },
                None,
                |reply| *reply == Response::Integer(0),
            )
            .await
        }
        (Ordered::SortedSet, 2) => {
            samples(bench, points, |i| Request::ZScore { key: key(), member: member(existing(i)) }, None, |reply| {
                matches!(reply, Response::String(Some(_)))
            })
            .await
        }
        (Ordered::SortedSet, 3) => {
            samples(bench, points, |_| Request::ZRange { key: key(), start: 0, stop: 9, with_scores: false }, None, strings(10)).await
        }
        (Ordered::SortedSet, 4) => {
            samples(bench, wholes, |_| Request::ZRange { key: key(), start: 0, stop: -1, with_scores: false }, None, strings(size))
                .await
        }
        // The stream grows by a quarter at most, and is put back to its
        // size after the round (not timed).
        (Ordered::Stream, 0) => {
            let timed = samples(
                bench,
                points.min(size / 4),
                |i| Request::XAdd { key: key(), id: "*".to_string(), fields: vec![("field".to_string(), format!("value-{:08}", i))] },
                None,
                |reply| matches!(reply, Response::String(Some(_))),
            )
            .await;
            bench.storage.set("c", ordered_value(shape, size)).await.unwrap();
            timed
        }
        // Ten entries from the middle: the bound is an ID that is there.
        (Ordered::Stream, 1) => {
            samples(
                bench,
                points,
                |i| Request::XRange { key: key(), start: format!("{}", size / 2 + (i * 7 + round) % 10), end: "+".to_string(), count: Some(10) },
                None,
                strings(30),
            )
            .await
        }
        (Ordered::Stream, 2) => {
            samples(bench, wholes, |_| Request::XRange { key: key(), start: "-".to_string(), end: "+".to_string(), count: None }, None, strings(3 * size))
                .await
        }
        _ => unreachable!("no such operation"),
    }
}

/// One sorted set and one stream of each size in each format: the time of
/// each command of [`SORTED_SET_OPERATIONS`] and [`STREAM_OPERATIONS`], and
/// the size of the table files after a flush.
///
/// The method is that of [`one_collection_by_size`]: each command timed on
/// its own, a cell the median over every sample of three rounds after a
/// discarded first one, the formats alternating which goes first, the
/// reads before the writes. `XADD` cannot be undone, so each of its rounds
/// adds at most a quarter of the stream's size (25 entries to the stream
/// of 100, which stays inline in format 2) and the stream is then stored
/// again at its size.
///
/// Format 2 stores a collection of 100 entries inline and the larger ones
/// as one record per entry (two per member of a sorted set).
#[tokio::test]
#[ignore = "measurement; run with --release -- --ignored --nocapture"]
async fn one_sorted_set_or_stream_by_size() {
    println!(
        "build: {}; one task; SyncMode::No; Request values straight to CommandExecutor::execute; median microseconds per command",
        if cfg!(debug_assertions) { "debug (use --release for real numbers)" } else { "release" },
    );
    for (shape, name, operations, order) in [
        (Ordered::SortedSet, "zset", &SORTED_SET_OPERATIONS[..], &[2usize, 3, 4, 1, 0][..]),
        (Ordered::Stream, "stream", &STREAM_OPERATIONS[..], &[1usize, 2, 0][..]),
    ] {
        print!("{:<6} {:>8} {:>7}", "type", "entries", "format");
        for operation in operations {
            print!(" {:>14}", operation);
        }
        println!(" {:>14}", "flushed bytes");
        for size in SIZES {
            let mut benches = Vec::new();
            for format in FORMATS {
                benches.push(one_ordered(format, shape, size).await);
            }
            let mut timings: [Vec<Vec<f64>>; 2] = [vec![Vec::new(); operations.len()], vec![Vec::new(); operations.len()]];
            for &operation in order {
                for round in 0..=ROUNDS {
                    for step in 0..2 {
                        let which = (round + step) % 2;
                        let timed = ordered_round(&benches[which].0, shape, size, operation, round).await;
                        if round > 0 {
                            timings[which][operation].extend(timed);
                        }
                    }
                }
            }
            let medians: Vec<Vec<f64>> =
                timings.iter().map(|format| format.iter().map(|samples| median(samples.clone()).0).collect()).collect();
            for (which, format) in FORMATS.iter().enumerate() {
                print!("{:<6} {:>8} {:>7}", name, size, format);
                for value in &medians[which] {
                    print!(" {:>14}", micros(*value));
                }
                println!(" {:>14}", benches[which].1);
            }
            print!("{:<6} {:>8} {:>7}", "", "", "f2/f1");
            for (format2, format1) in medians[1].iter().zip(&medians[0]) {
                print!(" {:>14.4}", format2 / format1);
            }
            println!(" {:>14.2}", benches[1].1 as f64 / benches[0].1 as f64);
        }
    }
}

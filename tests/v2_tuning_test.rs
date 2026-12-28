//! Storage format 2 under its index and read settings
//! ([`Format2Tuning`]): the prefix extractor, prefix seeks, the memtable
//! bloom filters, the data-block hash index, the blind `SET`, the flush
//! after many removed collections and the compaction of churned ones.
//!
//! None of the settings may change what a command replies or what is
//! stored, whichever were in effect when the data was written and whichever
//! are in effect when it is read. The tests here hold that:
//!
//! - at the level of RocksDB, for every pair of option sets: records
//!   written, flushed and compacted under one, then read under the other,
//!   by point reads and by [`PartScan`] in both seek modes, against a model;
//! - at the level of commands: a database that lives through three opens
//!   under changing settings gives the replies of one that never had any;
//! - for every iterator that has to see keys of more than one collection
//!   (the consistency checker, the migration readers, the graveyard drain
//!   at open), on a database open with the extractor and holding many
//!   collections in table files and in the memtable;
//! - that a format-1 database is opened with the options it always had;
//! - that a collection whose scans step over many removed records gets its
//!   key range compacted in the background, with the same replies as a
//!   database that never compacts, also while it is removed and made again
//!   and while the database is closed.

use diskdb::commands::CommandExecutor;
use diskdb::config::SyncMode;
use diskdb::protocol::{Request, Response};
use diskdb::storage::format::FORMAT_MARKER_KEY;
use diskdb::storage::migrate::digest::DigestSink;
use diskdb::storage::migrate::v1_reader::V1Reader;
use diskdb::storage::migrate::v2_reader::V2Reader;
use diskdb::storage::migrate::{Element, ExportSink, FormatReader, KeyInfo, Problem};
use diskdb::storage::rocksdb_storage::{
    database_options, format2_database_options, Format2Tuning, RocksDBStorage, StorageOptions,
};
use diskdb::storage::v2::elements::{PartScan, SeekMode};
use diskdb::storage::v2::keys;
use diskdb::storage::Storage;
use rocksdb::perf::{set_perf_stats, PerfContext, PerfMetric, PerfStatsLevel};
use rocksdb::{ReadOptions, WriteBatch, DB};
use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

const NONE: Format2Tuning = Format2Tuning::NONE;

/// The option sets the tests go through: nothing, everything, the
/// recommended set, and each setting on its own (the three that need the
/// extractor together with it).
fn tunings() -> Vec<(&'static str, Format2Tuning)> {
    vec![
        ("none", NONE),
        ("recommended", Format2Tuning::RECOMMENDED),
        (
            "everything",
            Format2Tuning {
                prefix_extractor: true,
                prefix_seek: true,
                memtable_prefix_bloom: true,
                memtable_whole_key_filter: true,
                data_block_hash_index: true,
                blind_set: true,
                teardown_flush_limit: 3,
                churn_compaction_limit: 3,
                churn_compaction_rest: 2,
            },
        ),
        ("extractor only", Format2Tuning { prefix_extractor: true, ..NONE }),
        ("extractor and prefix seek", Format2Tuning { prefix_extractor: true, prefix_seek: true, ..NONE }),
        (
            "extractor, prefix seek and memtable prefix bloom",
            Format2Tuning { prefix_extractor: true, prefix_seek: true, memtable_prefix_bloom: true, ..NONE },
        ),
        ("memtable whole-key filter", Format2Tuning { memtable_whole_key_filter: true, ..NONE }),
        ("data-block hash index", Format2Tuning { data_block_hash_index: true, ..NONE }),
        ("blind SET", Format2Tuning { blind_set: true, ..NONE }),
        ("flush after two removed collections", Format2Tuning { teardown_flush_limit: 2, ..NONE }),
        ("compaction after one removed record in a scan", Format2Tuning { churn_compaction_limit: 1, ..NONE }),
    ]
}

fn storage_options(format: u32, tuning: Format2Tuning, entries: usize, bytes: usize) -> StorageOptions {
    StorageOptions {
        new_database_format: format,
        inline_max_entries: entries,
        inline_max_bytes: bytes,
        block_cache_bytes: 8 * 1024 * 1024,
        background_threads: 2,
        sync_mode: SyncMode::No,
        format2: tuning,
        ..StorageOptions::default()
    }
}

/// The RocksDB options the server opens a format-2 database with under
/// `tuning`.
fn raw_options(tuning: Format2Tuning) -> rocksdb::Options {
    format2_database_options(&storage_options(2, tuning, 128, 4096))
}

struct Open {
    storage: Arc<RocksDBStorage>,
    executor: CommandExecutor,
}

fn open(path: &Path, options: &StorageOptions) -> Open {
    let storage = Arc::new(
        RocksDBStorage::with_options(path, options).unwrap_or_else(|e| panic!("cannot open {}: {}", path.display(), e)),
    );
    let executor = CommandExecutor::new(storage.clone());
    Open { storage, executor }
}

impl Open {
    async fn run(&self, request: Request) -> Response {
        match self.executor.execute(request.clone()).await {
            Ok(reply) => reply,
            // An error reply is a reply: the comparison covers it.
            Err(error) => Response::Error(format!("{}", error)),
        }
    }

    /// Run the consistency checker; panic on any problem. Returns
    /// (per-element collections, element records).
    fn check(&self) -> (u64, u64) {
        let report = self.storage.check().unwrap().expect("a format-2 database");
        assert!(report.problems.is_empty(), "the checker found: {:#?}", report.problems);
        (report.per_element_collections, report.elements)
    }
}

fn s(text: impl Into<String>) -> String {
    text.into()
}

// ---------------------------------------------------------------------------
// RocksDB level: records written under one option set, read under another
// ---------------------------------------------------------------------------

/// A deterministic generator (the numbers do not matter, only that every
/// run and every platform gets the same ones).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const PARTS: [u8; 5] = [0x00, 0x01, 0x7f, 0xfe, 0xff];

/// Collection IDs next to each other, around a carry between the bytes of
/// the ID, and far away.
fn collection_ids() -> Vec<u64> {
    let mut ids: Vec<u64> = (1..=12).collect();
    ids.extend([0xfe, 0xff, 0x100, 0x101, 0xffff, 0x1_0000, 0x00ff_ffff_ffff_fffe, u64::MAX - 2, u64::MAX - 1]);
    ids
}

fn suffixes() -> Vec<Vec<u8>> {
    let mut all: Vec<Vec<u8>> = vec![
        vec![],
        vec![0x00],
        vec![0x00, 0x00],
        vec![0x01],
        b"a".to_vec(),
        b"a\0".to_vec(),
        b"ab".to_vec(),
        b"b".to_vec(),
        vec![0x7f; 9],
        vec![0xff],
        vec![0xff, 0xff, 0xff],
    ];
    for position in [0u64, 1, 2, 1 << 63, (1 << 63) + 1, u64::MAX - 1, u64::MAX] {
        all.push(position.to_be_bytes().to_vec());
    }
    all
}

/// Other records of a format-2 database, around the element keyspace.
fn surroundings() -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut records = vec![
        (FORMAT_MARKER_KEY.to_vec(), b"marker".to_vec()),
        (keys::NEXT_CID_KEY.to_vec(), 9u64.to_be_bytes().to_vec()),
        (vec![], b"the empty user key".to_vec()),
        (vec![0x01], b"user key 01".to_vec()),
        (b"user".to_vec(), b"header".to_vec()),
        (vec![0x00, 0x00], b"reserved".to_vec()),
        (vec![0x00, 0x01], b"too short to be an element".to_vec()),
        (vec![0x00, 0x01, 0, 0, 0, 0, 0, 0, 0], b"nine bytes".to_vec()),
        (vec![0x00, 0x04, 1, 2, 3], b"unknown".to_vec()),
    ];
    for id in [1u64, 2, 0xff] {
        records.push((keys::directory_key(format!("key{}", id).as_bytes()), id.to_be_bytes().to_vec()));
    }
    records
}

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// What a scan of one part must return, from the model.
fn part_of(model: &Model, cid: u64, part: u8) -> Vec<(Vec<u8>, Vec<u8>)> {
    let (from, to) = keys::part_range(cid, part);
    model
        .range::<Vec<u8>, _>((Bound::Included(&from), Bound::Excluded(&to)))
        .map(|(key, value)| (key[keys::ELEMENT_KEY_FIXED_LEN..].to_vec(), value.clone()))
        .collect()
}

fn here(scan: &PartScan<'_>) -> Option<(Vec<u8>, Vec<u8>)> {
    scan.current().unwrap().map(|(suffix, value)| (suffix.to_vec(), value.to_vec()))
}

/// Every way a [`PartScan`] can be positioned and moved over one part,
/// against what the model says it must return.
fn check_part<'a>(make: &dyn Fn() -> PartScan<'a>, expected: &[(Vec<u8>, Vec<u8>)], probes: &[Vec<u8>], what: &str) {
    // Forwards from the start, to the end and one step beyond.
    let mut scan = make();
    scan.first();
    for record in expected {
        assert_eq!(here(&scan).as_ref(), Some(record), "{}: forwards", what);
        scan.next();
    }
    assert_eq!(here(&scan), None, "{}: after the last record", what);

    // Backwards from the end.
    let mut scan = make();
    scan.last();
    for record in expected.iter().rev() {
        assert_eq!(here(&scan).as_ref(), Some(record), "{}: backwards", what);
        scan.prev();
    }
    assert_eq!(here(&scan), None, "{}: before the first record", what);

    for probe in probes {
        let at = expected.partition_point(|(suffix, _)| suffix < probe);
        // The first record at or after the probe, then two steps on, then
        // back again across the turn.
        let mut scan = make();
        scan.seek(probe);
        for step in 0..3 {
            assert_eq!(here(&scan).as_ref(), expected.get(at + step), "{}: seek {:02x?} + {}", what, probe, step);
            if here(&scan).is_none() {
                break;
            }
            scan.next();
        }
        let mut scan = make();
        scan.seek(probe);
        if here(&scan).is_some() {
            scan.prev();
            let before = at.checked_sub(1).and_then(|index| expected.get(index));
            assert_eq!(here(&scan).as_ref(), before, "{}: seek {:02x?} then back", what, probe);
        }

        // The last record at or before the probe, then two steps back, then
        // forwards again across the turn.
        let upto = expected.partition_point(|(suffix, _)| suffix <= probe);
        let mut scan = make();
        scan.seek_for_prev(probe);
        for step in 0..3 {
            let wanted = upto.checked_sub(1 + step).and_then(|index| expected.get(index));
            assert_eq!(here(&scan).as_ref(), wanted, "{}: seek_for_prev {:02x?} - {}", what, probe, step);
            if here(&scan).is_none() {
                break;
            }
            scan.prev();
        }
        let mut scan = make();
        scan.seek_for_prev(probe);
        if here(&scan).is_some() {
            scan.next();
            assert_eq!(here(&scan).as_ref(), expected.get(upto), "{}: seek_for_prev {:02x?} then on", what, probe);
        }
    }
}

/// Everything a reader can ask of the records: every part of every
/// collection in both seek modes, on the database and on a snapshot; a
/// point read of every key that exists and of keys that do not; and a
/// total-order walk of the whole database.
fn check_everything(db: &DB, model: &Model, prefix_seek_allowed: bool, what: &str) {
    let mut probes = suffixes();
    probes.extend([b"aa".to_vec(), vec![0x00, 0x01], vec![0xfe], vec![0x80, 0, 0, 0, 0, 0, 0, 0, 0]]);
    let mut cids = collection_ids();
    // Collections that never had a record, between and beyond the others.
    cids.extend([13, 0x102, 0x7777, u64::MAX - 3]);
    let mut modes = vec![SeekMode::TotalOrder];
    if prefix_seek_allowed {
        modes.push(SeekMode::Prefix);
    }
    let snapshot = db.snapshot();
    for &cid in &cids {
        for part in PARTS {
            let expected = part_of(model, cid, part);
            for &mode in &modes {
                let label = format!("{}, collection {:#x} part {:#04x}, {:?}", what, cid, part, mode);
                check_part(&|| PartScan::with_mode(db, cid, part, mode), &expected, &probes, &label);
                check_part(
                    &|| PartScan::in_snapshot_with_mode(&snapshot, cid, part, mode),
                    &expected,
                    &probes[..6],
                    &format!("{} (snapshot)", label),
                );
            }
            // The constructors without a mode are total-order.
            check_part(&|| PartScan::new(db, cid, part), &expected, &probes[..2], what);
            check_part(&|| PartScan::in_snapshot(&snapshot, cid, part), &expected, &probes[..2], what);
        }
    }
    for (key, value) in model {
        assert_eq!(db.get(key).unwrap().as_ref(), Some(value), "{}: point read of {:02x?}", what, key);
        // A key that is not there: the same with one more byte, unless
        // that is a key too.
        let mut absent = key.clone();
        absent.push(0x5a);
        if !model.contains_key(&absent) {
            assert_eq!(db.get(&absent).unwrap(), None, "{}: point read of absent {:02x?}", what, absent);
        }
    }
    let mut total_order = ReadOptions::default();
    total_order.set_total_order_seek(true);
    let walked: Vec<(Vec<u8>, Vec<u8>)> = db
        .iterator_opt(rocksdb::IteratorMode::Start, total_order)
        .map(|entry| entry.map(|(key, value)| (key.to_vec(), value.to_vec())).unwrap())
        .collect();
    let all: Vec<(Vec<u8>, Vec<u8>)> = model.iter().map(|(key, value)| (key.clone(), value.clone())).collect();
    assert_eq!(walked.len(), all.len(), "{}: a walk of the whole database", what);
    assert_eq!(walked, all, "{}: a walk of the whole database", what);
}

fn apply(db: &DB, model: &mut Model, batch: WriteBatch, changes: Vec<(Vec<u8>, Option<Vec<u8>>)>) {
    db.write(batch).unwrap();
    for (key, value) in changes {
        match value {
            Some(value) => model.insert(key, value),
            None => model.remove(&key),
        };
    }
}

/// One stage of writing: about `share` in 100 of all possible element
/// records put, a few of the existing ones deleted, and (if asked) two
/// whole collections removed with a range delete, as a teardown does.
fn write_stage(db: &DB, model: &mut Model, rng: &mut Lcg, share: u64, stage: u8, teardown: &[u64]) {
    let suffixes = suffixes();
    for cid in collection_ids() {
        let mut batch = WriteBatch::default();
        let mut changes = Vec::new();
        // Every third collection has nothing in its first part, and two
        // collections have nothing at all, so that a scan's neighbours are
        // sometimes another part and sometimes another collection.
        for part in PARTS {
            if (cid % 3 == 0 && part == 0x00) || cid == 7 || cid == 0x100 {
                continue;
            }
            for suffix in &suffixes {
                let key = keys::element_key(cid, part, suffix);
                if rng.below(100) < share {
                    let value = format!("{}:{:x}:{:02x}:{}", stage, cid, part, rng.below(1000)).into_bytes();
                    batch.put(&key, &value);
                    changes.push((key, Some(value)));
                } else if model.contains_key(&key) && rng.below(100) < 15 {
                    batch.delete(&key);
                    changes.push((key, None));
                }
            }
        }
        apply(db, model, batch, changes);
    }
    for &cid in teardown {
        let (from, to) = keys::collection_range(cid);
        let mut batch = WriteBatch::default();
        batch.delete_range(&from[..], &to[..]);
        let gone: Vec<Vec<u8>> = model
            .range::<Vec<u8>, _>((Bound::Included(&from.to_vec()), Bound::Excluded(&to.to_vec())))
            .map(|(key, _)| key.clone())
            .collect();
        apply(db, model, batch, gone.into_iter().map(|key| (key, None)).collect());
    }
}

/// The life of one database: written, flushed and compacted under
/// `written_with`; closed; opened under `read_with`, read, written some
/// more (table files of both option sets and a memtable then hold records
/// of the same collections), and read again.
fn written_under_one_set_and_read_under_another(written_with: Format2Tuning, read_with: Format2Tuning, what: &str) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let mut model = Model::new();
    let mut rng = Lcg(0xD15C_DB);
    {
        let db = DB::open(&raw_options(written_with), &path).unwrap();
        let mut batch = WriteBatch::default();
        let mut changes = Vec::new();
        for (key, value) in surroundings() {
            batch.put(&key, &value);
            changes.push((key, Some(value)));
        }
        apply(&db, &mut model, batch, changes);
        write_stage(&db, &mut model, &mut rng, 55, 1, &[]);
        db.flush().unwrap();
        db.compact_range::<&[u8], &[u8]>(None, None);
        // A second generation in a table file of its own, with deletes and
        // two teardowns over what the compacted file holds.
        write_stage(&db, &mut model, &mut rng, 25, 2, &[5, 0xff]);
        db.flush().unwrap();
        check_everything(&db, &model, written_with.prefix_extractor, &format!("{}, before closing", what));
    }
    let db = DB::open(&raw_options(read_with), &path).unwrap();
    check_everything(&db, &model, read_with.prefix_extractor, &format!("{}, reopened", what));
    // A third generation in the memtable of the second option set, and a
    // fourth flushed under it.
    write_stage(&db, &mut model, &mut rng, 15, 3, &[11]);
    check_everything(&db, &model, read_with.prefix_extractor, &format!("{}, with a memtable", what));
    db.flush().unwrap();
    write_stage(&db, &mut model, &mut rng, 10, 4, &[]);
    db.compact_range::<&[u8], &[u8]>(None, None);
    check_everything(&db, &model, read_with.prefix_extractor, &format!("{}, compacted", what));
}

/// Every pair of option sets, in both orders and with itself. Only the
/// sets that differ in what RocksDB is told are taken: the seek mode, the
/// blind `SET`, the flush limit and the compaction of churned collections
/// are the engine's, and both seek modes are used here whenever the
/// extractor is there.
#[test]
fn records_written_under_any_settings_read_the_same_under_any_other() {
    let mut sets: Vec<(&'static str, Format2Tuning)> = Vec::new();
    for (name, tuning) in tunings() {
        let raw = Format2Tuning {
            prefix_seek: false,
            blind_set: false,
            teardown_flush_limit: 0,
            churn_compaction_limit: 0,
            churn_compaction_rest: 0,
            ..tuning
        };
        let raw = if raw.prefix_extractor { raw } else { Format2Tuning { memtable_prefix_bloom: false, ..raw } };
        if !sets.iter().any(|(_, known)| *known == raw) {
            sets.push((name, raw));
        }
    }
    assert_eq!(sets.len(), 7, "{:?}", sets);
    // The pairs are independent: run them on a few threads.
    let pairs: Vec<(usize, usize)> = (0..sets.len()).flat_map(|w| (0..sets.len()).map(move |r| (w, r))).collect();
    let workers = 4;
    std::thread::scope(|scope| {
        for worker in 0..workers {
            let sets = &sets;
            let pairs = &pairs;
            scope.spawn(move || {
                for (index, &(w, r)) in pairs.iter().enumerate() {
                    if index % workers != worker {
                        continue;
                    }
                    let what = format!("written with [{}], read with [{}]", sets[w].0, sets[r].0);
                    written_under_one_set_and_read_under_another(sets[w].1, sets[r].1, &what);
                }
            });
        }
    });
}

/// The hazard the seek modes exist for, shown on RocksDB itself, so that it
/// is known the tests above run with prefix filters that really filter: an
/// iterator of a database with the extractor that is sent to a key of one
/// collection without total-order seek does not see the records of the
/// collections before it.
#[test]
fn a_prefix_seek_across_collections_loses_records_and_part_scan_does_not() {
    let dir = TempDir::new().unwrap();
    let tuning = Format2Tuning { prefix_extractor: true, prefix_seek: true, ..NONE };
    let db = DB::open(&raw_options(tuning), dir.path().join("db")).unwrap();
    // Collections 2, 4, 6, ...: each odd collection ID has no record.
    let cids: Vec<u64> = (1..=200).map(|i| i * 2).collect();
    for &cid in &cids {
        for part in [0x00u8, 0xff] {
            for item in 0..3u64 {
                db.put(keys::element_key(cid, part, &item.to_be_bytes()), b"x").unwrap();
            }
        }
    }
    db.flush().unwrap();
    db.compact_range::<&[u8], &[u8]>(None, None);

    let mut lost = 0;
    for &cid in &cids {
        // What `PartScan::last` on part `ff` amounts to without the
        // total-order rule: a backward seek from the first key of the next
        // collection, which holds nothing.
        let target = keys::collection_prefix(cid + 1);
        let mut plain = db.raw_iterator_opt(ReadOptions::default());
        plain.seek_for_prev(target);
        let wanted = keys::element_key(cid, 0xff, &2u64.to_be_bytes());
        if plain.key() != Some(&wanted[..]) {
            lost += 1;
        }
        let mut total_order = ReadOptions::default();
        total_order.set_total_order_seek(true);
        let mut total = db.raw_iterator_opt(total_order);
        total.seek_for_prev(target);
        assert_eq!(total.key(), Some(&wanted[..]), "a total-order seek finds the record");

        // `PartScan` in prefix mode finds the last record of every part,
        // the last part included.
        for part in [0x00u8, 0xff] {
            let mut scan = PartScan::with_mode(&db, cid, part, SeekMode::Prefix);
            scan.last();
            assert_eq!(
                here(&scan),
                Some((2u64.to_be_bytes().to_vec(), b"x".to_vec())),
                "collection {} part {:#04x}",
                cid,
                part
            );
        }
    }
    // The filter has false positives, so not every one of the 200 seeks is
    // wrong; nearly all are.
    assert!(lost > 150, "only {} of {} cross-collection prefix seeks lost their record", lost, cids.len());
}

// ---------------------------------------------------------------------------
// Command level: a database that changes settings between opens
// ---------------------------------------------------------------------------

const KINDS: [&str; 5] = ["hash", "set", "list", "zset", "stream"];
const PER_KIND: usize = 12;

fn name(kind: &str, index: usize) -> String {
    format!("{}:{:02}", kind, index)
}

/// Sizes from 1 to 37: with thresholds of 8 entries, a mix of inline and
/// per-element collections.
fn size_of(index: usize) -> usize {
    1 + (index * 7) % 37
}

fn member(index: usize) -> String {
    format!("m{:04}", index)
}

async fn grow(db: &Open, kind: &str, key: &str, from: usize, to: usize) {
    for i in from..to {
        let request = match kind {
            "hash" => Request::HSet { key: s(key), field: member(i), value: format!("v{}", i) },
            "set" => Request::SAdd { key: s(key), members: vec![member(i)] },
            "list" => Request::RPush { key: s(key), values: vec![member(i)] },
            "zset" => Request::ZAdd { key: s(key), members: vec![(((i * 37) % 101) as f64 - 50.0, member(i))] },
            "stream" => Request::XAdd {
                key: s(key),
                id: format!("{}-{}", 1 + i / 3, i % 3),
                fields: vec![(s("f"), member(i)), (s("g"), format!("{}", i))],
            },
            other => panic!("{}", other),
        };
        db.run(request).await;
    }
}

/// The first writes: strings, JSON and collections of every type and of
/// sizes on both sides of the thresholds.
async fn stage_one(db: &Open) {
    for i in 0..40 {
        db.run(Request::Set { key: format!("string:{:02}", i), value: format!("value-{}", i) }).await;
    }
    db.run(Request::JsonSet { key: s("json:0"), path: s("$"), value: s("{\"a\":[1,2,3]}") }).await;
    for kind in KINDS {
        for index in 0..PER_KIND {
            grow(db, kind, &name(kind, index), 0, size_of(index)).await;
        }
    }
}

/// Changes of every kind to what stage one wrote: growth across the
/// thresholds, removal of single elements, score changes, pops, the removal
/// of the last element, `DEL` and `SET` over collections of both encodings,
/// collections made again under keys that had one.
async fn stage_two(db: &Open) {
    for kind in KINDS {
        // Grow the first three: the smallest crosses the thresholds here.
        for index in 0..3 {
            grow(db, kind, &name(kind, index), size_of(index), size_of(index) + 20).await;
        }
        // Remove whole collections with DEL and with SET.
        db.run(Request::Del { keys: vec![name(kind, 3), name(kind, 4)] }).await;
        db.run(Request::Set { key: name(kind, 5), value: s("now a string") }).await;
        db.run(Request::Set { key: name(kind, 6), value: s("now a string") }).await;
        // And make a new one under a key that lost its own.
        grow(db, kind, &name(kind, 4), 100, 130).await;
    }
    for index in 7..10 {
        let size = size_of(index);
        let some: Vec<String> = (0..size).step_by(2).map(member).collect();
        db.run(Request::HDel { key: name("hash", index), fields: some.clone() }).await;
        db.run(Request::SRem { key: name("set", index), members: some.clone() }).await;
        db.run(Request::ZRem { key: name("zset", index), members: some }).await;
        for i in (1..size).step_by(2) {
            db.run(Request::ZAdd { key: name("zset", index), members: vec![(1000.0 - i as f64, member(i))] }).await;
            db.run(Request::HSet { key: name("hash", index), field: member(i), value: s("changed") }).await;
        }
        for _ in 0..size / 3 {
            db.run(Request::LPop { key: name("list", index), count: None }).await;
            db.run(Request::RPop { key: name("list", index), count: None }).await;
        }
    }
    // Empty a collection element by element.
    let all: Vec<String> = (0..size_of(10)).map(member).collect();
    db.run(Request::HDel { key: name("hash", 10), fields: all.clone() }).await;
    db.run(Request::SRem { key: name("set", 10), members: all.clone() }).await;
    db.run(Request::ZRem { key: name("zset", 10), members: all }).await;
    for _ in 0..size_of(10) {
        db.run(Request::LPop { key: name("list", 10), count: None }).await;
    }
    for i in 0..40 {
        if i % 4 == 0 {
            db.run(Request::Del { keys: vec![format!("string:{:02}", i)] }).await;
        } else if i % 4 == 1 {
            db.run(Request::Append { key: format!("string:{:02}", i), value: s("+") }).await;
        }
    }
}

/// A third round, smaller, so that the last open has its own memtable over
/// the table files of the first two.
async fn stage_three(db: &Open) {
    for kind in KINDS {
        grow(db, kind, &name(kind, 11), size_of(11), size_of(11) + 9).await;
        grow(db, kind, &name(kind, 3), 200, 215).await;
        db.run(Request::Set { key: name(kind, 0), value: s("replaced") }).await;
        db.run(Request::Del { keys: vec![name(kind, 1)] }).await;
    }
    for i in 0..40 {
        db.run(Request::Set { key: format!("string:{:02}", i), value: format!("third-{}", i) }).await;
    }
    db.run(Request::Set { key: s("hash:02"), value: s("x") }).await;
    grow(db, "set", "hash:02", 0, 3).await;
}

async fn walk(db: &Open, replies: &mut Vec<Response>, make: impl Fn(String) -> Request) {
    let mut cursor = s("0");
    for _ in 0..200 {
        let reply = db.run(make(cursor.clone())).await;
        let next = match &reply {
            Response::Array(parts) => match parts.first() {
                Some(Response::String(Some(next))) => next.clone(),
                _ => s("0"),
            },
            _ => s("0"),
        };
        replies.push(reply);
        if next == "0" {
            return;
        }
        cursor = next;
    }
    panic!("a walk did not end");
}

/// Every read command on every key the stages touch and on keys that never
/// existed, whatever the key holds. Commands for another type answer
/// `WRONGTYPE`, which is compared like any reply.
async fn read_everything(db: &Open) -> Vec<Response> {
    let mut keys: Vec<String> = (0..40).map(|i| format!("string:{:02}", i)).collect();
    keys.push(s("json:0"));
    keys.push(s("never"));
    for kind in KINDS {
        keys.extend((0..PER_KIND).map(|index| name(kind, index)));
    }
    let mut replies = Vec::new();
    for key in &keys {
        let k = || key.clone();
        let requests = vec![
            Request::Type { key: k() },
            Request::Exists { keys: vec![k()] },
            Request::Get { key: k() },
            Request::HGetAll { key: k() },
            Request::HGet { key: k(), field: member(1) },
            Request::HGet { key: k(), field: member(104) },
            Request::HGet { key: k(), field: s("absent") },
            Request::HExists { key: k(), field: member(2) },
            Request::SMembers { key: k() },
            Request::SIsMember { key: k(), member: member(3) },
            Request::SIsMember { key: k(), member: s("absent") },
            Request::SCard { key: k() },
            Request::LLen { key: k() },
            Request::LRange { key: k(), start: 0, stop: -1 },
            Request::LRange { key: k(), start: 0, stop: 2 },
            Request::LRange { key: k(), start: 5, stop: 11 },
            Request::LRange { key: k(), start: -3, stop: -1 },
            Request::ZCard { key: k() },
            Request::ZRange { key: k(), start: 0, stop: -1, with_scores: true },
            Request::ZRange { key: k(), start: 0, stop: 2, with_scores: false },
            Request::ZRange { key: k(), start: 6, stop: 9, with_scores: true },
            Request::ZRange { key: k(), start: -3, stop: -1, with_scores: true },
            Request::ZRange { key: k(), start: -8, stop: -6, with_scores: false },
            Request::ZScore { key: k(), member: member(1) },
            Request::ZScore { key: k(), member: s("absent") },
            Request::XLen { key: k() },
            Request::XRange { key: k(), start: s("-"), end: s("+"), count: None },
            Request::XRange { key: k(), start: s("3"), end: s("+"), count: Some(4) },
            Request::XRange { key: k(), start: s("2-1"), end: s("5-0"), count: None },
            Request::JsonGet { key: k(), path: s("$") },
        ];
        for request in requests {
            replies.push(db.run(request).await);
        }
        walk(db, &mut replies, |cursor| Request::HScan { key: k(), cursor, count: Some(4), pattern: None }).await;
        walk(db, &mut replies, |cursor| Request::SScan { key: k(), cursor, count: Some(5), pattern: None }).await;
        walk(db, &mut replies, |cursor| Request::ZScan { key: k(), cursor, count: Some(3), pattern: None }).await;
    }
    replies
}

/// What a life saw: the replies at each point it read, and what the checker
/// counted there.
type Seen = Vec<(Vec<Response>, (u64, u64))>;

/// A database that is opened three times, under three option sets, and
/// written to each time: the first writes are flushed and compacted, the
/// second flushed, the third left in the memtable.
async fn life(sets: [Format2Tuning; 3]) -> Seen {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let options = |tuning| storage_options(2, tuning, 8, 256);
    let mut seen = Seen::new();

    let db = open(&path, &options(sets[0]));
    assert_eq!(db.storage.format2_tuning(), Some(sets[0]));
    stage_one(&db).await;
    seen.push((read_everything(&db).await, db.check()));
    db.storage.flush().await.unwrap();
    db.storage.compact();
    seen.push((read_everything(&db).await, db.check()));
    drop(db);

    let db = open(&path, &options(sets[1]));
    assert_eq!(db.storage.format2_tuning(), Some(sets[1]));
    seen.push((read_everything(&db).await, db.check()));
    stage_two(&db).await;
    seen.push((read_everything(&db).await, db.check()));
    db.storage.flush().await.unwrap();
    seen.push((read_everything(&db).await, db.check()));
    drop(db);

    let db = open(&path, &options(sets[2]));
    seen.push((read_everything(&db).await, db.check()));
    stage_three(&db).await;
    seen.push((read_everything(&db).await, db.check()));
    db.storage.flush().await.unwrap();
    db.storage.compact();
    seen.push((read_everything(&db).await, db.check()));
    seen
}

fn assert_same(seen: &Seen, reference: &Seen, what: &str) {
    assert_eq!(seen.len(), reference.len());
    for (point, ((replies, counted), (wanted, wanted_count))) in seen.iter().zip(reference).enumerate() {
        assert_eq!(counted, wanted_count, "{}: what the checker counted at point {}", what, point);
        assert_eq!(replies.len(), wanted.len(), "{}: number of replies at point {}", what, point);
        for (index, (reply, wanted)) in replies.iter().zip(wanted).enumerate() {
            assert_eq!(reply, wanted, "{}: reply {} at point {}", what, index, point);
        }
    }
}

/// The reference life has no settings at all, so it is storage format 2 as
/// it was before the settings existed. It must itself have used both
/// encodings and removed collections.
async fn reference_life() -> Seen {
    let reference = life([NONE; 3]).await;
    let collections: Vec<u64> = reference.iter().map(|(_, (collections, _))| *collections).collect();
    assert!(collections.iter().all(|&count| count >= 15), "per-element collections at each point: {:?}", collections);
    assert!(reference[0].0.len() > 3000, "only {} replies are compared", reference[0].0.len());
    reference
}

/// Every option set as the one a database is written, flushed and compacted
/// under, then every other as the one it is reopened and changed under,
/// then the first again.
async fn lives_starting_with(first: &[usize]) {
    let reference = reference_life().await;
    let sets = tunings();
    for &a in first {
        for (b_name, b) in &sets {
            let what = format!("[{}] then [{}] then [{}]", sets[a].0, b_name, sets[a].0);
            assert_same(&life([sets[a].1, *b, sets[a].1]).await, &reference, &what);
        }
    }
}

// Three tests so that they run side by side.
#[tokio::test]
async fn a_database_replies_the_same_whatever_settings_it_lived_under_1() {
    lives_starting_with(&[0, 1, 2]).await;
}

#[tokio::test]
async fn a_database_replies_the_same_whatever_settings_it_lived_under_2() {
    lives_starting_with(&[3, 4, 5]).await;
}

#[tokio::test]
async fn a_database_replies_the_same_whatever_settings_it_lived_under_3() {
    lives_starting_with(&[6, 7, 8, 9, 10]).await;
    assert_eq!(tunings().len(), 11, "every option set must start a life in one of the three tests");
}

/// Three different sets in a row, in every rotation of a few triples.
#[tokio::test]
async fn a_database_replies_the_same_under_three_different_settings_in_a_row() {
    let reference = reference_life().await;
    let sets = tunings();
    for triple in [[1, 0, 4], [4, 7, 1], [5, 6, 8], [0, 2, 3], [8, 5, 0], [7, 1, 6], [9, 2, 1], [10, 9, 5], [2, 10, 0]] {
        let what = format!("[{}] then [{}] then [{}]", sets[triple[0]].0, sets[triple[1]].0, sets[triple[2]].0);
        let lived = life([sets[triple[0]].1, sets[triple[1]].1, sets[triple[2]].1]).await;
        assert_same(&lived, &reference, &what);
    }
}

// ---------------------------------------------------------------------------
// The options a database is really opened with
// ---------------------------------------------------------------------------

/// The newest `OPTIONS-*` file RocksDB wrote in a database directory: the
/// options of the last open, as RocksDB itself understood them.
fn options_file(path: &Path) -> String {
    let newest = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("OPTIONS-"))
        .max()
        .expect("an OPTIONS file");
    std::fs::read_to_string(path.join(newest)).unwrap()
}

fn option(file: &str, name: &str) -> String {
    let wanted = format!("{}=", name);
    let mut found = file.lines().map(str::trim).filter(|line| line.starts_with(&wanted));
    let line = found.next().unwrap_or_else(|| panic!("no option {} in:\n{}", name, file));
    assert!(found.next().is_none(), "option {} appears twice", name);
    line[wanted.len()..].to_string()
}

/// What the format-2 settings change, as an OPTIONS file shows it.
fn tunable(file: &str) -> [String; 5] {
    [
        option(file, "prefix_extractor"),
        option(file, "memtable_prefix_bloom_size_ratio"),
        option(file, "memtable_whole_key_filtering"),
        option(file, "data_block_index_type"),
        option(file, "whole_key_filtering"),
    ]
}

/// The option code of the server as it was before storage format 2 had
/// settings of its own, kept here word for word. A format-1 database must
/// be opened with exactly this, whatever `StorageOptions::format2` says.
fn options_before_format2_settings(block_cache_bytes: usize, background_threads: usize) -> rocksdb::Options {
    let mut opts = rocksdb::Options::default();
    opts.create_if_missing(true);
    opts.set_compression_type(rocksdb::DBCompressionType::Lz4);
    opts.increase_parallelism(background_threads.clamp(1, 64) as i32);
    let mut table = rocksdb::BlockBasedOptions::default();
    table.set_bloom_filter(10.0, false);
    table.set_block_cache(&rocksdb::Cache::new_lru_cache(block_cache_bytes));
    opts.set_block_based_table_factory(&table);
    opts
}

#[tokio::test]
async fn a_format1_database_is_opened_with_the_options_it_always_had() {
    let dir = TempDir::new().unwrap();
    let plain = dir.path().join("plain");
    drop(DB::open(&options_before_format2_settings(8 * 1024 * 1024, 2), &plain).unwrap());
    let wanted = options_file(&plain);
    assert_eq!(
        tunable(&wanted),
        ["nullptr", "0.000000", "false", "kDataBlockBinarySearch", "true"].map(String::from),
        "what the options were before format 2 had settings"
    );
    assert_eq!(option(&wanted, "compression"), "kLZ4Compression");
    assert!(option(&wanted, "filter_policy").starts_with("bloomfilter"), "{}", option(&wanted, "filter_policy"));
    // The function the server builds them with, whatever the settings say.
    for (name, tuning) in tunings() {
        let direct = dir.path().join("direct");
        drop(DB::open(&database_options(&storage_options(1, tuning, 128, 4096)), &direct).unwrap());
        assert_eq!(options_file(&direct), wanted, "database_options under [{}]", name);
        std::fs::remove_dir_all(&direct).unwrap();
    }

    for (name, tuning) in tunings() {
        let path = dir.path().join(format!("format1-{}", name.replace(' ', "-")));
        // Twice: the open that creates the database and the open that
        // finds it there.
        for round in 0..2 {
            let db = open(&path, &storage_options(1, tuning, 128, 4096));
            assert_eq!(db.storage.format().format_version, 1);
            assert_eq!(db.storage.format2_tuning(), None);
            db.run(Request::Set { key: s("k"), value: s("v") }).await;
            drop(db);
            // Every option, not only the ones format 2 changes: the two
            // files must be the same text.
            assert_eq!(options_file(&path), wanted, "format 1 under [{}], open {}", name, round);
        }
        // A database made by an older version, without a marker, is
        // format 1 too, even when new databases are to be format 2.
        let unmarked = dir.path().join(format!("unmarked-{}", name.replace(' ', "-")));
        {
            let db = DB::open(&options_before_format2_settings(8 * 1024 * 1024, 2), &unmarked).unwrap();
            db.put(b"old", b"data").unwrap();
        }
        let db = open(&unmarked, &storage_options(2, tuning, 128, 4096));
        assert_eq!(db.storage.format().format_version, 1);
        drop(db);
        assert_eq!(options_file(&unmarked), wanted, "an unmarked database under [{}]", name);
    }
}

#[tokio::test]
async fn a_format2_database_is_opened_with_its_settings_and_with_nothing_else_changed() {
    let dir = TempDir::new().unwrap();
    let plain = dir.path().join("plain");
    drop(DB::open(&options_before_format2_settings(8 * 1024 * 1024, 2), &plain).unwrap());
    let before = options_file(&plain);

    for (name, tuning) in tunings() {
        let path = dir.path().join(format!("format2-{}", name.replace(' ', "-")));
        let extractor = if tuning.prefix_extractor { keys::PREFIX_EXTRACTOR_NAME } else { "nullptr" };
        let memtable_bloom =
            (tuning.prefix_extractor && tuning.memtable_prefix_bloom) || tuning.memtable_whole_key_filter;
        let wanted = [
            extractor.to_string(),
            if memtable_bloom { "0.020000" } else { "0.000000" }.to_string(),
            tuning.memtable_whole_key_filter.to_string(),
            if tuning.data_block_hash_index { "kDataBlockBinaryAndHash" } else { "kDataBlockBinarySearch" }.to_string(),
            // Whole keys stay in the table filters under every setting.
            "true".to_string(),
        ];
        // The open that creates the database, the open that finds it, and
        // an open after one with no settings at all.
        for round in 0..4 {
            let settings = if round == 2 { NONE } else { tuning };
            let db = open(&path, &storage_options(2, settings, 128, 4096));
            assert_eq!(db.storage.format().format_version, 2);
            assert_eq!(db.storage.format2_tuning(), Some(settings));
            db.run(Request::Set { key: format!("k{}", round), value: s("v") }).await;
            drop(db);
            let file = options_file(&path);
            if round == 2 {
                assert_eq!(file, before, "format 2 with no settings is opened like format 1");
                continue;
            }
            assert_eq!(tunable(&file), wanted, "format 2 under [{}], open {}", name, round);
            // Nothing else differs from the options of format 1.
            let rest = |text: &str| -> Vec<String> {
                text.lines()
                    .filter(|line| {
                        let line = line.trim();
                        ![
                            "prefix_extractor=",
                            "memtable_prefix_bloom_size_ratio=",
                            "memtable_whole_key_filtering=",
                            "data_block_index_type=",
                        ]
                        .iter()
                        .any(|option| line.starts_with(option))
                    })
                    .map(String::from)
                    .collect()
            };
            assert_eq!(rest(&file), rest(&before), "format 2 under [{}]", name);
        }
    }
}

// ---------------------------------------------------------------------------
// Iterators that cross collections, on a database open with the extractor
// ---------------------------------------------------------------------------

/// Counts what a migration reader delivers.
#[derive(Default)]
struct Counting {
    keys: u64,
    elements: u64,
    problems: Vec<Vec<u8>>,
}

impl ExportSink for Counting {
    fn begin_key(&mut self, _: &KeyInfo<'_>) -> diskdb::error::Result<()> {
        self.keys += 1;
        Ok(())
    }

    fn element(&mut self, _: &Element<'_>) -> diskdb::error::Result<()> {
        self.elements += 1;
        Ok(())
    }

    fn end_key(&mut self) -> diskdb::error::Result<()> {
        Ok(())
    }

    fn problem(&mut self, key: &[u8], _: &Problem) -> diskdb::error::Result<()> {
        self.problems.push(key.to_vec());
        Ok(())
    }
}

const MANY: usize = 60;
const EACH: usize = 12;

/// 60 collections of each type, all per-element, and 100 strings; a third
/// of it compacted, a third in a flushed file, a third in the memtable.
/// Returns (keys, elements as the checker counts records, elements as a
/// reader delivers them).
async fn many_collections(db: &Open) -> (u64, u64, u64) {
    for round in 0..3 {
        for index in (round..MANY).step_by(3) {
            for kind in KINDS {
                grow(db, kind, &name(kind, index), 0, EACH).await;
            }
        }
        for i in (round..100).step_by(3) {
            db.run(Request::Set { key: format!("string:{:02}", i), value: s("v") }).await;
        }
        match round {
            0 => {
                db.storage.flush().await.unwrap();
                db.storage.compact();
            }
            1 => db.storage.flush().await.unwrap(),
            _ => {}
        }
    }
    // Removals over all of that. A removed collection leaves a range
    // tombstone and removed elements leave point tombstones; an iterator
    // steps over what they cover by seeking again inside RocksDB, to a key
    // of some collection, which is where an iterator that does not seek in
    // total order loses the rest of the database.
    let mut removed = 0;
    let mut thinned = 0;
    for index in 0..MANY {
        // The last three were made last in their round, so they have the
        // greatest collection IDs of their table file (or memtable): the
        // key after their tombstone has a prefix that file never saw.
        if index % 10 == 9 || index >= MANY - 3 {
            removed += 1;
            for kind in KINDS {
                db.run(Request::Del { keys: vec![name(kind, index)] }).await;
            }
        } else if index % 10 == 8 {
            thinned += 1;
            let most: Vec<String> = (0..EACH - 3).map(member).collect();
            db.run(Request::HDel { key: name("hash", index), fields: most.clone() }).await;
            db.run(Request::SRem { key: name("set", index), members: most.clone() }).await;
            db.run(Request::ZRem { key: name("zset", index), members: most }).await;
            for _ in 0..EACH - 3 {
                db.run(Request::LPop { key: name("list", index), count: None }).await;
            }
        }
    }
    let kept = MANY - removed;
    let keys = (kept * KINDS.len() + 100) as u64;
    // Hashes, sets, sorted sets and lists lost elements; streams cannot.
    let shrinkable = ((kept - thinned) * EACH + thinned * 3) as u64;
    let in_collections = 4 * shrinkable + (kept * EACH) as u64;
    // A sorted set has two records per member.
    let records = in_collections + shrinkable;
    // A reader delivers the value of a string as one element.
    (keys, records, in_collections + 100)
}

#[tokio::test]
async fn the_checker_and_the_format2_reader_see_every_collection_under_every_setting() {
    for (name, tuning) in tunings() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        // Thresholds of 2 entries: every collection is per element.
        let db = open(&path, &storage_options(2, tuning, 2, 64));
        let (keys, records, delivered) = many_collections(&db).await;
        let report = db.storage.check().unwrap().unwrap();
        assert!(report.problems.is_empty(), "[{}]: {:#?}", name, report.problems);
        assert_eq!(report.headers, keys, "[{}]: headers the checker saw", name);
        let collections = keys - 100;
        assert_eq!(report.per_element_collections, collections, "[{}]", name);
        assert_eq!(report.directory_records, collections, "[{}]", name);
        assert_eq!(report.elements, records, "[{}]: element records the checker saw", name);
        assert_eq!(report.collections.len() as u64, collections, "[{}]", name);
        assert_eq!(report.next_cid.is_some(), true, "[{}]", name);
        db.storage.flush().await.unwrap();
        drop(db);

        // The reader the migration uses, on the database opened directly
        // with the same RocksDB options, the extractor included.
        let raw = DB::open(&raw_options(tuning), &path).unwrap();
        let mut counting = Counting::default();
        V2Reader::new(&raw, 0).export(&mut counting).unwrap();
        assert_eq!((counting.keys, counting.elements), (keys, delivered), "[{}]: what the reader delivered", name);
        assert!(counting.problems.is_empty(), "[{}]: {:02x?}", name, counting.problems);
        let mut digest = DigestSink::new();
        V2Reader::new(&raw, 0).export(&mut digest).unwrap();
        drop(raw);

        // The same content read with no settings at all.
        let raw = DB::open(&raw_options(NONE), &path).unwrap();
        let mut plain = DigestSink::new();
        V2Reader::new(&raw, 0).export(&mut plain).unwrap();
        assert_eq!(digest.digest(), plain.digest(), "[{}]: the digest of the database", name);
        assert_eq!(digest.digest().keys, keys);
        assert_eq!(digest.digest().elements, delivered);
        drop(raw);

        // Every collection removed: the element keyspace is nothing but
        // tombstones, from the first key of the database on. The checker
        // and the reader must get past all of them to the strings.
        let db = open(&path, &storage_options(2, tuning, 2, 64));
        for index in 0..MANY {
            for kind in KINDS {
                db.run(Request::Del { keys: vec![format!("{}:{:02}", kind, index)] }).await;
            }
        }
        for flushed in [false, true] {
            if flushed {
                db.storage.flush().await.unwrap();
            }
            let report = db.storage.check().unwrap().unwrap();
            assert!(report.problems.is_empty(), "[{}]: {:#?}", name, report.problems);
            assert_eq!((report.headers, report.elements, report.directory_records), (100, 0, 0), "[{}]", name);
        }
        drop(db);
        let raw = DB::open(&raw_options(tuning), &path).unwrap();
        let mut counting = Counting::default();
        V2Reader::new(&raw, 0).export(&mut counting).unwrap();
        assert_eq!((counting.keys, counting.elements), (100, 100), "[{}]: the reader, after the removals", name);
        assert!(counting.problems.is_empty(), "[{}]: {:02x?}", name, counting.problems);
    }
}

/// The format-1 reader is never given a database with the extractor by the
/// migration, which opens its source with plain options. It seeks in total
/// order all the same, and this holds it to that: a format-1 database with
/// ordinary keys and with keys from before the reserved namespace existed
/// that happen to look like element keys of many collections.
#[test]
fn the_format1_reader_sees_every_key_of_a_database_opened_with_the_extractor() {
    for (name, tuning) in tunings() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let value = bincode::serialize(&diskdb::data_types::DataType::String(s("v"))).unwrap();
        {
            let db = DB::open(&raw_options(tuning), &path).unwrap();
            for i in 0..300u64 {
                db.put(format!("key:{:03}", i), &value).unwrap();
                // Looks like the first record of collection i + 1.
                db.put(keys::element_key(i + 1, 0, b"x"), &value).unwrap();
                // More keys of the kind, removed again one by one or as a
                // range: an iterator steps over long runs of removed keys
                // by seeking again, to a key that has a prefix.
                for extra in 0..12u64 {
                    db.put(keys::element_key(i + 1, 1, &extra.to_be_bytes()), &value).unwrap();
                }
                if i % 2 == 0 {
                    for extra in 0..12u64 {
                        db.delete(keys::element_key(i + 1, 1, &extra.to_be_bytes())).unwrap();
                    }
                } else {
                    let mut batch = WriteBatch::default();
                    batch.delete_range(keys::part_prefix(i + 1, 1), keys::part_prefix(i + 1, 2));
                    db.write(batch).unwrap();
                }
                if i == 100 {
                    db.flush().unwrap();
                    db.compact_range::<&[u8], &[u8]>(None, None);
                }
                if i == 200 {
                    db.flush().unwrap();
                }
            }
        }
        let db = DB::open(&raw_options(tuning), &path).unwrap();
        // The last "collection" of each table file, removed whole: the
        // key after its tombstone has a prefix that file never saw.
        for cid in [101u64, 201, 300] {
            let (from, to) = keys::collection_range(cid);
            let mut batch = WriteBatch::default();
            batch.delete_range(from, to);
            db.write(batch).unwrap();
        }
        for flushed in [false, true] {
            if flushed {
                db.flush().unwrap();
            }
            let mut counting = Counting::default();
            V1Reader::new(&db).export(&mut counting).unwrap();
            assert_eq!(counting.keys, 300, "[{}]: ordinary keys", name);
            assert_eq!(counting.problems.len(), 297, "[{}]: keys in the reserved namespace", name);
        }
    }
}

/// Graveyard records are finished at open, by an iterator over the
/// graveyard and one range delete per record. Here the records name 40
/// collections, and the database is opened with each option set.
#[tokio::test]
async fn the_graveyard_is_drained_at_open_under_every_setting() {
    for (name, tuning) in tunings() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let db = open(&path, &storage_options(2, tuning, 2, 64));
        for index in 0..10 {
            grow(&db, "set", &name_of("kept", index), 0, 5).await;
        }
        db.storage.flush().await.unwrap();
        let (collections, elements) = db.check();
        assert_eq!((collections, elements), (10, 50));
        drop(db);
        {
            // Elements that no header owns, and the graveyard records that
            // ask for their removal, in table files and in the log.
            let raw = DB::open(&raw_options(tuning), &path).unwrap();
            for cid in 500..540u64 {
                for item in 0..4u64 {
                    raw.put(keys::element_key(cid, 0, &item.to_be_bytes()), b"").unwrap();
                }
                raw.put(keys::graveyard_key(cid), b"").unwrap();
                if cid == 510 {
                    raw.flush().unwrap();
                    raw.compact_range::<&[u8], &[u8]>(None, None);
                }
                if cid == 525 {
                    raw.flush().unwrap();
                }
            }
            // The collection ID counter has to cover them.
            raw.put(keys::NEXT_CID_KEY, 2048u64.to_be_bytes()).unwrap();
        }
        let db = open(&path, &storage_options(2, tuning, 2, 64));
        assert_eq!(db.check(), (10, 50), "[{}]: the graveyard was not drained", name);
        for index in 0..10 {
            let reply = db.run(Request::SCard { key: name_of("kept", index) }).await;
            assert_eq!(reply, Response::Integer(5), "[{}]", name);
        }
    }
}

fn name_of(prefix: &str, index: usize) -> String {
    format!("{}:{:02}", prefix, index)
}

/// A backup is a checkpoint of the files, whatever wrote them. One made
/// under any settings opens under any other and holds the same data.
#[tokio::test]
async fn a_backup_made_under_any_settings_opens_under_any_other() {
    let sets = tunings();
    for (index, (name, tuning)) in sets.iter().enumerate() {
        let dir = TempDir::new().unwrap();
        let options = StorageOptions { backup_dir: Some(dir.path().join("backups")), ..storage_options(2, *tuning, 8, 256) };
        let db = open(&dir.path().join("db"), &options);
        stage_one(&db).await;
        db.storage.flush().await.unwrap();
        stage_two(&db).await;
        let wanted = read_everything(&db).await;
        let counted = db.check();
        let reply = db.run(Request::Backup { name: Some(s("copy")) }).await;
        let Response::String(Some(backup)) = reply else { panic!("BACKUP replied {:?}", reply) };
        drop(db);

        let (other_name, other) = &sets[(index + 4) % sets.len()];
        let copy = open(Path::new(&backup), &storage_options(2, *other, 8, 256));
        assert_eq!(copy.check(), counted, "a backup made under [{}], opened under [{}]", name, other_name);
        let read = read_everything(&copy).await;
        assert_eq!(read.len(), wanted.len());
        for (position, (reply, wanted)) in read.iter().zip(&wanted).enumerate() {
            assert_eq!(reply, wanted, "reply {} of a backup made under [{}], opened under [{}]", position, name, other_name);
        }
    }
}

// ---------------------------------------------------------------------------
// The blind SET
// ---------------------------------------------------------------------------

/// `SET` over a per-element collection of every type removes all of it,
/// with the blind path on, wherever the collection's records are: in the
/// memtable, in a flushed file, in a compacted one, and after a reopen
/// (when only the table filters can say that a directory record exists).
#[tokio::test]
async fn a_blind_set_never_orphans_a_per_element_collection() {
    for (name, tuning) in tunings() {
        if !tuning.blind_set {
            continue;
        }
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let options = storage_options(2, tuning, 4, 64);
        let mut db = open(&path, &options);
        // Where the collection is when it is overwritten.
        for place in ["memtable", "flushed", "compacted", "reopened"] {
            for kind in KINDS {
                grow(&db, kind, &format!("{}:{}", place, kind), 0, 30).await;
            }
            // Plain keys beside them: strings and collections small enough
            // to be inline.
            for i in 0..20 {
                db.run(Request::Set { key: format!("{}:plain:{}", place, i), value: s("old") }).await;
                grow(&db, KINDS[i % 5], &format!("{}:small:{}", place, i), 0, 2).await;
            }
            match place {
                "memtable" => {}
                "flushed" => db.storage.flush().await.unwrap(),
                "compacted" => {
                    db.storage.flush().await.unwrap();
                    db.storage.compact();
                }
                _ => {
                    db.storage.flush().await.unwrap();
                    drop(db);
                    db = open(&path, &options);
                }
            }
            let (collections, _) = db.check();
            assert_eq!(collections, 5, "[{}], {}: one collection of each type is per element", name, place);
            let before = db.storage.format2_counters().unwrap();

            for kind in KINDS {
                let key = format!("{}:{}", place, kind);
                assert_eq!(db.run(Request::Set { key: key.clone(), value: s("new") }).await, Response::Ok);
                assert_eq!(db.run(Request::Get { key: key.clone() }).await, Response::String(Some(s("new"))));
                assert_eq!(db.run(Request::Type { key }).await, Response::String(Some(s("string"))));
            }
            // Nothing of the five collections is left: no header, no
            // directory record, no element. The checker would report an
            // element without an owner.
            assert_eq!(db.check(), (0, 0), "[{}], {}: SET left part of a collection behind", name, place);
            let after = db.storage.format2_counters().unwrap();
            assert_eq!(after.teardowns - before.teardowns, 5, "[{}], {}", name, place);
            assert_eq!(after.blind_sets, before.blind_sets, "[{}], {}: a blind SET over a collection", name, place);

            // The plain keys take the blind path (all but the few whose
            // directory key a filter cannot rule out), and the result is
            // the same.
            for i in 0..20 {
                for key in [format!("{}:plain:{}", place, i), format!("{}:small:{}", place, i)] {
                    assert_eq!(db.run(Request::Set { key: key.clone(), value: s("new") }).await, Response::Ok);
                    assert_eq!(db.run(Request::Get { key }).await, Response::String(Some(s("new"))));
                }
            }
            let blind = db.storage.format2_counters().unwrap().blind_sets - after.blind_sets;
            assert!(blind >= 30, "[{}], {}: only {} of 40 SETs of plain keys were blind", name, place, blind);
            assert_eq!(db.check(), (0, 0));
            // A reserved key is refused before anything else.
            let reply = db.run(Request::Set { key: s("\0x"), value: s("v") }).await;
            assert!(matches!(&reply, Response::Error(text) if text.contains("reserved")), "{:?}", reply);
        }
    }
}

/// `SET`, `DEL` and writes that convert, on the same few keys from four
/// tasks at once. Each command holds its key's lock, so a `SET` can never
/// decide "no collection here" while another command is making one. At the
/// end no element may be without an owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blind_sets_beside_conversions_on_the_same_keys_leave_no_orphans() {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(open(&dir.path().join("db"), &storage_options(2, Format2Tuning::RECOMMENDED, 2, 64)));
    let mut tasks = Vec::new();
    for task in 0..4u64 {
        let db = db.clone();
        tasks.push(tokio::spawn(async move {
            let mut rng = Lcg(task + 1);
            for step in 0..1500 {
                let key = format!("k{}", rng.below(3));
                let kind = KINDS[rng.below(5) as usize];
                match rng.below(10) {
                    0..=3 => {
                        db.run(Request::Set { key, value: format!("{}", step) }).await;
                    }
                    4 => {
                        db.run(Request::Del { keys: vec![key] }).await;
                    }
                    // Wrong-type errors are part of the mix.
                    _ => grow(&db, kind, &key, step, step + 4).await,
                }
                if step % 64 == 0 {
                    tokio::task::yield_now().await;
                }
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let counters = db.storage.format2_counters().unwrap();
    assert!(counters.conversions > 50 && counters.teardowns > 50 && counters.blind_sets > 50, "{:?}", counters);
    db.check();
    // Overwrite the three keys; whatever they held is gone entirely.
    for key in ["k0", "k1", "k2"] {
        db.run(Request::Set { key: s(key), value: s("end") }).await;
    }
    assert_eq!(db.check(), (0, 0));
}

// ---------------------------------------------------------------------------
// The flush after many removed collections
// ---------------------------------------------------------------------------

#[tokio::test]
async fn removed_collections_past_the_limit_ask_for_a_flush_and_nothing_is_lost() {
    for limit in [0u32, 3] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let options = storage_options(2, Format2Tuning { teardown_flush_limit: limit, ..NONE }, 4, 64);
        let db = open(&path, &options);
        for kind in KINDS {
            grow(&db, kind, &format!("kept:{}", kind), 0, 30).await;
            for i in 0..10 {
                grow(&db, kind, &format!("gone:{}:{}", i, kind), 0, 30).await;
            }
        }
        let mut kept = Vec::new();
        for kind in KINDS {
            kept.push(db.storage.get(&format!("kept:{}", kind)).await.unwrap());
        }
        assert_eq!(db.check().0, 55, "limit {}", limit);
        assert_eq!(db.storage.rocksdb_property("rocksdb.live-sst-files-size"), Some(0), "limit {}: nothing is flushed yet", limit);

        // Fifty removals, one to a batch; between them, reads of what stays.
        for i in 0..10 {
            for (index, kind) in KINDS.into_iter().enumerate() {
                let key = format!("gone:{}:{}", i, kind);
                assert_eq!(db.run(Request::Del { keys: vec![key.clone()] }).await, Response::Integer(1));
                assert_eq!(db.run(Request::Exists { keys: vec![key] }).await, Response::Integer(0));
                let stays = format!("kept:{}", KINDS[(index + i) % 5]);
                assert_eq!(db.storage.get(&stays).await.unwrap(), kept[(index + i) % 5], "limit {}", limit);
            }
        }
        let counters = db.storage.format2_counters().unwrap();
        assert_eq!(counters.teardowns, 50, "limit {}", limit);
        assert_eq!(counters.teardown_flushes, if limit == 0 { 0 } else { 16 }, "limit {}", limit);
        if limit > 0 {
            // The flush is not waited for by the command; it does happen.
            let mut waited = 0;
            while db.storage.rocksdb_property("rocksdb.live-sst-files-size") == Some(0) {
                waited += 1;
                assert!(waited < 3000, "no table file after the flushes that were asked for");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        } else {
            assert_eq!(db.storage.rocksdb_property("rocksdb.live-sst-files-size"), Some(0));
        }
        assert_eq!(db.check().0, 5, "limit {}", limit);
        for (index, kind) in KINDS.into_iter().enumerate() {
            assert_eq!(db.storage.get(&format!("kept:{}", kind)).await.unwrap(), kept[index], "limit {}", limit);
        }
        // And after a reopen, which also starts the count again.
        drop(db);
        let db = open(&path, &options);
        assert_eq!(db.check().0, 5, "limit {}", limit);
        for (index, kind) in KINDS.into_iter().enumerate() {
            assert_eq!(db.storage.get(&format!("kept:{}", kind)).await.unwrap(), kept[index], "limit {}", limit);
        }
        assert_eq!(db.storage.format2_counters().unwrap().teardown_flushes, 0);
    }
}

// ---------------------------------------------------------------------------
// The compaction of a churned collection
// ---------------------------------------------------------------------------

const LONG: std::time::Duration = std::time::Duration::from_secs(120);

/// Compactions of churned collections at `limit`, one after the other
/// with no rest between them, so that a test does not wait for the rests.
fn churn_options(limit: u32) -> StorageOptions {
    let tuning = Format2Tuning { churn_compaction_limit: limit, churn_compaction_rest: 0, ..Format2Tuning::RECOMMENDED };
    storage_options(2, tuning, 4, 64)
}

/// Run `request` and count the tombstones RocksDB's iterators stepped over
/// for it. RocksDB counts per thread: only for a test on one thread.
async fn stepped_over(db: &Open, request: Request) -> (Response, u64) {
    set_perf_stats(PerfStatsLevel::EnableCount);
    let context = PerfContext::default();
    let before = context.metric(PerfMetric::InternalDeleteSkippedCount);
    let reply = db.run(request).await;
    let after = context.metric(PerfMetric::InternalDeleteSkippedCount);
    set_perf_stats(PerfStatsLevel::Disable);
    (reply, after - before)
}

/// One change to the churned collection `c` of `kind`: an entry that sorts
/// before the ones that stay is added and the one added twenty changes ago
/// is removed; in a sorted set a member gets a new score.
async fn churn_once(db: &Open, kind: &str, i: usize) {
    let added = |i: usize| format!("a{:05}", i);
    match kind {
        "hash" => {
            db.run(Request::HSet { key: s("c"), field: added(i), value: format!("{}", i) }).await;
            if i >= 20 {
                db.run(Request::HDel { key: s("c"), fields: vec![added(i - 20)] }).await;
            }
        }
        "set" => {
            db.run(Request::SAdd { key: s("c"), members: vec![added(i)] }).await;
            if i >= 20 {
                db.run(Request::SRem { key: s("c"), members: vec![added(i - 20)] }).await;
            }
        }
        "zset" => {
            db.run(Request::ZAdd { key: s("c"), members: vec![(1000.0 + i as f64 * 3.0, member(i % 100))] }).await;
        }
        other => panic!("{}", other),
    }
}

fn whole_read(kind: &str) -> Request {
    match kind {
        "hash" => Request::HGetAll { key: s("c") },
        "set" => Request::SMembers { key: s("c") },
        "zset" => Request::ZRange { key: s("c"), start: 0, stop: -1, with_scores: true },
        other => panic!("{}", other),
    }
}

async fn churn_reads(db: &Open, kind: &str) -> Vec<Response> {
    let mut replies = vec![db.run(whole_read(kind)).await];
    match kind {
        "hash" => walk(db, &mut replies, |cursor| Request::HScan { key: s("c"), cursor, count: Some(5), pattern: None }).await,
        "set" => walk(db, &mut replies, |cursor| Request::SScan { key: s("c"), cursor, count: Some(5), pattern: None }).await,
        _ => {
            replies.push(db.run(Request::ZRange { key: s("c"), start: 0, stop: 4, with_scores: false }).await);
            replies.push(db.run(Request::ZRange { key: s("c"), start: -5, stop: -1, with_scores: true }).await);
            walk(db, &mut replies, |cursor| Request::ZScan { key: s("c"), cursor, count: Some(7), pattern: None }).await;
        }
    }
    replies
}

/// The same thousand changes and the same reads between them on a database
/// that never compacts a churned collection and on one that does. Every
/// reply is the same; the first is left with its tombstones, also after a
/// flush, and the second is not.
#[tokio::test]
async fn a_churned_collection_is_compacted_in_the_background_and_replies_as_one_that_is_not() {
    const LIMIT: u32 = 40;
    for kind in ["hash", "set", "zset"] {
        let dir = TempDir::new().unwrap();
        let plain = open(&dir.path().join("plain"), &churn_options(0));
        let tuned_path = dir.path().join("tuned");
        let tuned = open(&tuned_path, &churn_options(LIMIT));
        for db in [&plain, &tuned] {
            grow(db, kind, "c", 0, 100).await;
            grow(db, kind, "beside", 0, 30).await;
        }
        for i in 0..1000 {
            churn_once(&plain, kind, i).await;
            churn_once(&tuned, kind, i).await;
            if i % 25 == 24 {
                assert_eq!(churn_reads(&tuned, kind).await, churn_reads(&plain, kind).await, "{} after {} changes", kind, i + 1);
            }
        }
        let counters = plain.storage.format2_counters().unwrap();
        assert_eq!((counters.churn_requests, counters.churn_looks, counters.churn_compactions), (0, 0, 0), "{}", kind);
        assert!(plain.storage.wait_for_churn_compactions(std::time::Duration::ZERO));
        // The scans asked while the commands ran; the commands waited for
        // nothing.
        assert!(tuned.storage.format2_counters().unwrap().churn_requests >= 1, "{}", kind);
        // Whatever is still wrong after the last change, a read finds and
        // the compaction it asks for removes.
        for _ in 0..3 {
            assert!(tuned.storage.wait_for_churn_compactions(LONG), "{}: the compactions did not end", kind);
            tuned.run(whole_read(kind)).await;
            tuned.run(Request::HScan { key: s("c"), cursor: s("0"), count: Some(5), pattern: None }).await;
            tuned.run(Request::SScan { key: s("c"), cursor: s("0"), count: Some(5), pattern: None }).await;
            tuned.run(Request::ZRange { key: s("c"), start: 0, stop: 4, with_scores: false }).await;
        }
        assert!(tuned.storage.wait_for_churn_compactions(LONG), "{}: the compactions did not end", kind);
        let counters = tuned.storage.format2_counters().unwrap();
        assert!(counters.churn_compactions >= 1 && counters.churn_compactions <= counters.churn_requests, "{}: {:?}", kind, counters);

        let (reply, left) = stepped_over(&tuned, whole_read(kind)).await;
        let (wanted, left_plain) = stepped_over(&plain, whole_read(kind)).await;
        assert_eq!(reply, wanted, "{}", kind);
        assert!(left_plain >= 900, "{}: only {} tombstones in the database that does not compact", kind, left_plain);
        // Fewer than a read may step over: the limit, and three more for
        // its 121 steps.
        assert!(left < 43, "{}: a read still steps over {} tombstones", kind, left);
        // A flush does not remove them.
        plain.storage.flush().await.unwrap();
        let (_, flushed) = stepped_over(&plain, whole_read(kind)).await;
        assert!(flushed >= 900, "{}: {} tombstones after a flush", kind, flushed);

        assert_eq!(tuned.check(), plain.check(), "{}", kind);
        let last = churn_reads(&plain, kind).await;
        assert_eq!(churn_reads(&tuned, kind).await, last, "{}", kind);
        drop(tuned);
        let tuned = open(&tuned_path, &churn_options(LIMIT));
        assert_eq!(churn_reads(&tuned, kind).await, last, "{} after a reopen", kind);
        assert_eq!(tuned.check(), plain.check(), "{}", kind);
    }
}

/// A scan asks when it stepped over the limit and over the limit again for
/// every 2,000 steps it took: with a limit of 400, over 400 tombstones and
/// one more for every five steps. A collection that is not scanned is
/// scanned by the background thread after eight times the limit of
/// removals, by the same rule; a list is never counted.
#[tokio::test]
async fn a_scan_asks_for_a_compaction_only_when_tombstones_are_many_for_what_it_read() {
    let dir = TempDir::new().unwrap();
    let db = open(&dir.path().join("db"), &churn_options(400));
    let counts = |db: &Open| {
        let counters = db.storage.format2_counters().unwrap();
        (counters.churn_requests, counters.churn_looks, counters.churn_compactions)
    };
    grow(&db, "hash", "c", 0, 3000).await;
    // Three hundred fields spread through the hash go.
    for i in (0..3000).step_by(10) {
        assert_eq!(db.run(Request::HDel { key: s("c"), fields: vec![member(i)] }).await, Response::Integer(1));
    }
    // A read of everything steps over 300 tombstones in 2,701 steps, and
    // may step over 940.
    let (before, over) = stepped_over(&db, Request::HGetAll { key: s("c") }).await;
    assert_eq!(over, 300);
    assert!(db.storage.wait_for_churn_compactions(LONG));
    assert_eq!(counts(&db), (0, 0, 0));
    // The first 387 fields that were left go too: 430 tombstones in a row
    // at the front, 687 in all. The read of everything may step over 862
    // in its 2,314 steps.
    for i in (0..430).filter(|i| i % 10 != 0) {
        assert_eq!(db.run(Request::HDel { key: s("c"), fields: vec![member(i)] }).await, Response::Integer(1));
    }
    let (before_front, over) = stepped_over(&db, Request::HGetAll { key: s("c") }).await;
    assert_eq!(over, 687);
    assert_eq!(counts(&db), (0, 0, 0));
    // A scan of five from the start steps over the 430, and may step over
    // 401 in its six steps.
    let (page, over) = stepped_over(&db, Request::HScan { key: s("c"), cursor: s("0"), count: Some(5), pattern: None }).await;
    assert!((430..=432).contains(&over), "{}", over);
    assert_eq!(counts(&db), (1, 0, 0));
    assert!(db.storage.wait_for_churn_compactions(LONG));
    assert_eq!(counts(&db), (1, 0, 1));
    let (again, over) = stepped_over(&db, Request::HScan { key: s("c"), cursor: s("0"), count: Some(5), pattern: None }).await;
    assert_eq!((again, over), (page, 0));
    let (after, over) = stepped_over(&db, Request::HGetAll { key: s("c") }).await;
    assert_eq!((&after, over), (&before_front, 0));
    assert_ne!(after, before);

    // Unread from here on. A hundred fields are removed and put back over
    // and over: every removal counts, and none leaves a tombstone a scan
    // would step over. After 3,200 removals the background thread looks,
    // and finds nothing to compact.
    let busy_fields = |from: usize| -> Vec<Request> {
        (from..from + 100)
            .filter(|i| i % 10 != 0)
            .flat_map(|i| {
                [
                    Request::HDel { key: s("c"), fields: vec![member(i)] },
                    Request::HSet { key: s("c"), field: member(i), value: s("back") },
                ]
            })
            .collect()
    };
    let mut rounds = 0;
    while counts(&db).1 < 1 {
        for request in busy_fields(500) {
            db.run(request).await;
        }
        assert!(db.storage.wait_for_churn_compactions(LONG));
        rounds += 1;
        assert!(rounds < 100, "no look after {} rounds of 90 removals", rounds);
    }
    assert_eq!(counts(&db), (2, 1, 1));
    // Nine hundred fields go for good; the next look finds them.
    for i in (1000..2000).filter(|i| i % 10 != 0) {
        assert_eq!(db.run(Request::HDel { key: s("c"), fields: vec![member(i)] }).await, Response::Integer(1));
    }
    while counts(&db).1 < 2 {
        for request in busy_fields(500) {
            db.run(request).await;
        }
        assert!(db.storage.wait_for_churn_compactions(LONG));
        rounds += 1;
        assert!(rounds < 200, "no second look after {} rounds of 90 removals", rounds);
    }
    assert_eq!(counts(&db), (3, 2, 2));
    let (_, over) = stepped_over(&db, Request::HGetAll { key: s("c") }).await;
    assert!(over < 100, "{}", over);
    db.check();

    // A list used as a queue leaves a tombstone per pop, and none where a
    // read goes.
    let db = open(&dir.path().join("queue"), &churn_options(1));
    grow(&db, "list", "queue", 0, 50).await;
    for i in 0..500 {
        db.run(Request::RPush { key: s("queue"), values: vec![format!("pushed-{}", i)] }).await;
        db.run(Request::LPop { key: s("queue"), count: None }).await;
        let (_, over) = stepped_over(&db, Request::LRange { key: s("queue"), start: 0, stop: -1 }).await;
        assert_eq!(over, 0);
    }
    assert!(db.storage.wait_for_churn_compactions(LONG));
    assert_eq!(counts(&db), (0, 0, 0));
    db.check();
}

/// A collection that is changed and never scanned: the background thread
/// looks at it after every eighty removals (limit 10) and compacts it, so
/// the first scan there ever is steps over few tombstones.
#[tokio::test]
async fn a_collection_that_loses_many_records_unread_is_compacted_before_anything_scans_it() {
    for kind in ["hash", "set", "zset"] {
        let dir = TempDir::new().unwrap();
        let db = open(&dir.path().join("db"), &churn_options(10));
        let plain = open(&dir.path().join("plain"), &churn_options(0));
        grow(&db, kind, "c", 0, 30).await;
        grow(&plain, kind, "c", 0, 30).await;
        for i in 0..2000 {
            churn_once(&db, kind, i).await;
            churn_once(&plain, kind, i).await;
            if i % 100 == 99 {
                // So that the outcome does not depend on how fast the
                // background thread is.
                assert!(db.storage.wait_for_churn_compactions(LONG));
            }
        }
        assert!(db.storage.wait_for_churn_compactions(LONG));
        let counters = db.storage.format2_counters().unwrap();
        // No scan has asked: every request was a look.
        assert_eq!(counters.churn_requests, counters.churn_looks, "{}: {:?}", kind, counters);
        assert!(counters.churn_looks >= 10 && counters.churn_compactions >= 5, "{}: {:?}", kind, counters);
        let (reply, over) = stepped_over(&db, whole_read(kind)).await;
        let (wanted, over_plain) = stepped_over(&plain, whole_read(kind)).await;
        assert_eq!(reply, wanted, "{}", kind);
        assert!(over_plain >= 1900, "{}: {}", kind, over_plain);
        assert!(over <= 200, "{}: the first scan steps over {} tombstones", kind, over);
        assert_eq!(db.check(), plain.check());
    }
}

/// Collections are churned, scanned, removed whole and made again from four
/// tasks while every scan that steps over a tombstone asks for a compaction
/// of the collection it read. Nothing may be left without an owner, and
/// what is there must be what its header says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compactions_beside_removals_and_conversions_of_the_same_collections_harm_nothing() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let tuning = Format2Tuning { churn_compaction_limit: 1, churn_compaction_rest: 0, ..Format2Tuning::RECOMMENDED };
    let db = Arc::new(open(&path, &storage_options(2, tuning, 2, 64)));
    let mut tasks = Vec::new();
    for task in 0..4u64 {
        let db = db.clone();
        tasks.push(tokio::spawn(async move {
            let mut rng = Lcg(task + 11);
            for step in 0..2500usize {
                let key = format!("k{}", rng.below(4));
                let entry = member(rng.below(40) as usize);
                let request = match rng.below(16) {
                    0..=2 => Request::HSet { key, field: entry, value: format!("{}", step) },
                    3 => Request::HDel { key, fields: vec![entry] },
                    4..=5 => Request::SAdd { key, members: vec![entry] },
                    6 => Request::SRem { key, members: vec![entry] },
                    7..=8 => Request::ZAdd { key, members: vec![(rng.below(1000) as f64, entry)] },
                    9 => Request::ZRem { key, members: vec![entry] },
                    10 => Request::HGetAll { key },
                    11 => Request::SMembers { key },
                    12 => Request::ZRange { key, start: 0, stop: 5, with_scores: false },
                    13 => Request::HScan { key, cursor: s("0"), count: Some(3), pattern: None },
                    14 => Request::ZRange { key, start: -3, stop: -1, with_scores: true },
                    _ if rng.below(8) == 0 => Request::Del { keys: vec![key] },
                    _ => Request::Type { key },
                };
                db.run(request).await;
                if step % 64 == 0 {
                    tokio::task::yield_now().await;
                }
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert!(db.storage.wait_for_churn_compactions(LONG));
    let counters = db.storage.format2_counters().unwrap();
    assert!(counters.conversions > 10 && counters.teardowns + counters.emptied > 10, "{:?}", counters);
    assert!(counters.churn_compactions >= 10, "{:?}", counters);
    let counted = db.check();
    let mut values = Vec::new();
    for i in 0..4 {
        values.push(db.storage.get(&format!("k{}", i)).await.unwrap());
    }
    // The same after a reopen, with no compaction any more.
    let db = Arc::try_unwrap(db).ok().expect("the tasks are over");
    drop(db);
    let db = open(&path, &storage_options(2, Format2Tuning::NONE, 2, 64));
    assert_eq!(db.check(), counted);
    for (i, value) in values.iter().enumerate() {
        assert_eq!(&db.storage.get(&format!("k{}", i)).await.unwrap(), value);
    }
    for i in 0..4 {
        db.run(Request::Del { keys: vec![format!("k{}", i)] }).await;
    }
    assert_eq!(db.check(), (0, 0));
}

/// A database is closed while its background thread is compacting, or is
/// about to: the close does not wait for the compaction, the directory can
/// be opened again at once, and everything is there.
#[tokio::test]
async fn closing_a_database_in_the_middle_of_a_compaction_neither_waits_nor_loses_anything() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let options = churn_options(1);
    // Enough beside the collection that a compaction takes a while: the
    // strings are in the files it rewrites.
    {
        let db = open(&path, &churn_options(0));
        let filler = "x".repeat(300);
        for i in 0..20_000 {
            db.storage.set(&format!("string:{:06}", i), diskdb::data_types::DataType::String(format!("{}{}", i, filler))).await.unwrap();
        }
        grow(&db, "hash", "c", 0, 60).await;
        db.storage.flush().await.unwrap();
    }
    let mut unfinished = 0;
    let mut compactions = 0;
    let mut slowest = std::time::Duration::ZERO;
    let mut longest = std::time::Duration::ZERO;
    let mut expected = 60usize;
    for round in 0..25usize {
        let db = open(&path, &options);
        // Something for the flush of the compaction to write everywhere.
        for i in 0..200 {
            db.run(Request::Set { key: format!("string:{:06}", (round * 977 + i * 101) % 20_000), value: format!("round {}", round) }).await;
        }
        for i in 0..30 {
            churn_once(&db, "hash", round * 30 + i).await;
        }
        if round == 0 {
            expected += 20;
        }
        let Response::Array(fields) = db.run(Request::HGetAll { key: s("c") }).await else { panic!("not an array") };
        assert_eq!(fields.len(), 2 * expected, "round {}", round);
        let asked = db.storage.format2_counters().unwrap().churn_requests;
        assert!(asked >= 1, "round {}: the read did not ask", round);
        // Close at another moment of the compaction every round, and
        // every fifth time after it.
        match round % 5 {
            0 => {}
            4 => {
                let waiting = std::time::Instant::now();
                assert!(db.storage.wait_for_churn_compactions(LONG));
                longest = longest.max(waiting.elapsed());
            }
            moment => tokio::time::sleep(std::time::Duration::from_millis([0, 1, 4, 16][moment])).await,
        }
        let counters = db.storage.format2_counters().unwrap();
        if counters.churn_compactions < counters.churn_requests {
            unfinished += 1;
        }
        compactions += counters.churn_compactions;
        let Open { storage, executor } = db;
        drop(executor);
        let closing = std::time::Instant::now();
        drop(Arc::try_unwrap(storage).ok().expect("nothing else holds the storage"));
        slowest = slowest.max(closing.elapsed());
        // The next open is at once, and must find the directory free.
    }
    assert!(unfinished >= 5, "only {} of 25 closes came before the compaction was over", unfinished);
    assert!(compactions >= 5, "only {} compactions were waited for", compactions);
    assert!(slowest < std::time::Duration::from_secs(5), "a close took {:?}", slowest);
    let db = open(&path, &churn_options(0));
    assert_eq!(db.check().0, 1);
    let Response::Array(fields) = db.run(Request::HGetAll { key: s("c") }).await else { panic!("not an array") };
    assert_eq!(fields.len(), 2 * expected);
    for i in (0..20_000).step_by(997) {
        assert!(db.storage.get(&format!("string:{:06}", i)).await.unwrap().is_some());
    }
    println!(
        "{} closes before the end of a compaction, {} compactions finished (the longest wait for one {:?}), slowest close {:?}",
        unfinished, compactions, longest, slowest
    );
}

/// After a compaction the background thread starts no other for a multiple
/// of the time the first took. A request that waits for the end of a rest
/// delays no command and no close.
#[tokio::test]
async fn the_background_thread_rests_after_a_compaction() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    // A rest of a million times the compaction: longer than the test.
    let tuning = Format2Tuning { churn_compaction_limit: 1, churn_compaction_rest: 1_000_000, ..Format2Tuning::RECOMMENDED };
    let db = open(&path, &storage_options(2, tuning, 4, 64));
    let counts = |db: &Open| {
        let counters = db.storage.format2_counters().unwrap();
        (counters.churn_requests, counters.churn_compactions)
    };
    for key in ["c", "d"] {
        grow(&db, "hash", key, 0, 30).await;
    }
    let scan = |key: &str| Request::HScan { key: s(key), cursor: s("0"), count: Some(5), pattern: None };
    // Nothing rests before the first.
    db.run(Request::HDel { key: s("c"), fields: vec![member(0)] }).await;
    let (first, over) = stepped_over(&db, scan("c")).await;
    assert_eq!((over, counts(&db).0), (1, 1));
    assert!(db.storage.wait_for_churn_compactions(LONG));
    assert_eq!(counts(&db), (1, 1));
    assert_eq!(stepped_over(&db, scan("c")).await, (first, 0));
    // The second is asked for and waits.
    db.run(Request::HDel { key: s("d"), fields: vec![member(0)] }).await;
    let (second, over) = stepped_over(&db, scan("d")).await;
    assert_eq!((over, counts(&db).0), (1, 2));
    assert!(!db.storage.wait_for_churn_compactions(std::time::Duration::from_millis(300)));
    assert_eq!(counts(&db), (2, 1));
    // Commands go on meanwhile, and a scan of the collection that waits
    // does not ask again.
    assert_eq!(stepped_over(&db, scan("d")).await, (second.clone(), 1));
    assert_eq!(counts(&db), (2, 1));
    let Open { storage, executor } = db;
    drop(executor);
    let closing = std::time::Instant::now();
    drop(Arc::try_unwrap(storage).ok().expect("nothing else holds the storage"));
    assert!(closing.elapsed() < std::time::Duration::from_secs(5), "the close took {:?}", closing.elapsed());
    let db = open(&path, &storage_options(2, NONE, 4, 64));
    assert_eq!(db.check().0, 2);
    assert_eq!(stepped_over(&db, scan("d")).await, (second, 1));
}

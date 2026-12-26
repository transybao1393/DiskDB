//! Migration between storage formats 1 and 2 (`src/storage/migrate`).
//!
//! What is here:
//!
//! - the digest: SipHash test vectors, the two vectors of the
//!   specification, and what the digest must and must not depend on;
//! - the format-1 reader and writer against bincode, byte for byte and
//!   over randomized and damaged values;
//! - round trips 1 -> 2 -> 1 -> 2 over a database made by a seeded
//!   generator, with both threshold settings: the digest is the same at
//!   every hop and every key reads the same;
//! - the real server on a migrated database, compared command by command
//!   with a format-1 server on the original;
//! - every refusal, with the exact list of keys, and the source untouched;
//! - a migration against a running server, an injected digest mismatch,
//!   damaged sources, and an interruption at every step followed by a
//!   server start and by `--resume`;
//! - the command line.
//!
//! The databases are made by a generator in this file (`generate`), not by
//! the one in `tests/differential_test.rs`: values are stored with
//! `Storage::set` on a format-1 database, which can also store what no
//! command can any more (streams with free-form IDs, empty collections).

use diskdb::config::SyncMode;
use diskdb::data_types::{DataType, StreamEntry};
use diskdb::storage::format::FormatMarker;
use diskdb::storage::migrate::digest::{self, DigestSink, MigrationDigest};
use diskdb::storage::migrate::refuse::{v1_value_len, Refusal, RefusalReason};
use diskdb::storage::migrate::swap::{self, Leftover};
use diskdb::storage::migrate::v1_reader::{self, V1Reader};
use diskdb::storage::migrate::v1_writer::V1Encoder;
use diskdb::storage::migrate::v2_reader::V2Reader;
use diskdb::storage::migrate::{
    self, check_database, migrate, Element, ExportSink, FormatReader, KeyInfo, MigrateOptions, MigrationStatus, Problem,
    Step, TestHook, ValueType,
};
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::v2::cid::encode_next_cid;
use diskdb::storage::v2::header::{begin_record, per_element_record, CountedBody, Encoding, PerElementBody};
use diskdb::storage::v2::inline;
use diskdb::storage::v2::keys;
use diskdb::storage::Storage;
use diskdb::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

mod common;

const DEADLINE: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(future)
}

fn open(path: &Path, format: u32) -> Arc<RocksDBStorage> {
    let options = StorageOptions { sync_mode: SyncMode::No, new_database_format: format, ..StorageOptions::default() };
    Arc::new(RocksDBStorage::with_options(path, &options).unwrap())
}

/// Flush and close a storage, so that the directory is at rest.
fn close(storage: Arc<RocksDBStorage>) {
    block_on(storage.flush()).unwrap();
    drop(storage);
}

/// Every file of a directory with its bytes.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().unwrap().is_dir() {
            for (inner, bytes) in snapshot(&entry.path()) {
                files.insert(format!("{}/{}", name, inner), bytes);
            }
        } else {
            files.insert(name, std::fs::read(entry.path()).unwrap());
        }
    }
    files
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

fn migrating(path: &Path) -> PathBuf {
    swap::migrating_path(path)
}

/// Names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

fn marker_of(path: &Path) -> Option<FormatMarker> {
    swap::read_marker(path).unwrap()
}

fn digest_of(path: &Path) -> MigrationDigest {
    let outcome = check_database(path).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.problems);
    outcome.digest
}

fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    digits.chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap()).collect()
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        self.below(denominator) < numerator
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

/// Text that the protocol can carry over RESP and that is easy to get
/// wrong: empty, spaces, CR, LF, NUL, text that is not ASCII, long text.
fn token(rng: &mut Rng) -> String {
    const ODD: &[&str] = &["", " ", "a b", "line\r\nbreak", "\n", "\r", "nul\0inside", "\u{e9}\u{6f22}\u{5b57}", "0", "-1", "tab\there"];
    match rng.below(10) {
        0 | 1 => rng.pick(ODD).to_string(),
        2 => format!("long-{}-{}", rng.next(), "x".repeat(rng.below(600) as usize)),
        _ => format!("t{}", rng.below(5000)),
    }
}

fn score(rng: &mut Rng) -> f64 {
    const ODD: &[f64] = &[0.0, -0.0, 1.5, -2.5, f64::INFINITY, f64::NEG_INFINITY, 1e300, -1e-300, 100.0];
    if rng.chance(1, 3) {
        *rng.pick(ODD)
    } else {
        (rng.below(2001) as f64) - 1000.0
    }
}

fn size(rng: &mut Rng) -> usize {
    match rng.below(10) {
        0 => 0,
        1 => 1,
        2..=6 => 2 + rng.below(8) as usize,
        7 | 8 => 20 + rng.below(80) as usize,
        _ => 130 + rng.below(300) as usize,
    }
}

fn fields(rng: &mut Rng) -> HashMap<String, String> {
    (0..rng.below(4)).map(|_| (token(rng), token(rng))).collect()
}

fn value(rng: &mut Rng) -> DataType {
    match rng.below(9) {
        0 => DataType::String(token(rng)),
        1 => DataType::List((0..size(rng)).map(|_| token(rng)).collect()),
        2 => DataType::Set((0..size(rng)).map(|_| token(rng)).collect()),
        3 => DataType::Hash((0..size(rng)).map(|_| (token(rng), token(rng))).collect()),
        4 => DataType::SortedSet((0..size(rng)).map(|_| (token(rng), score(rng))).collect()),
        5 => {
            let text = token(rng);
            DataType::Json(match rng.below(4) {
                0 => serde_json::json!({ "name": text, "n": rng.below(100), "nested": { "list": [1, 2.5, null, true] } }),
                1 => serde_json::json!([text, "", " ", -3]),
                2 => serde_json::json!(text),
                _ => serde_json::json!(rng.below(1000)),
            })
        }
        // A stream as XADD makes it: canonical IDs that rise.
        6 | 7 => {
            let mut ms = rng.below(1000);
            let mut seq = 0u64;
            let mut entries = Vec::new();
            for _ in 0..size(rng) {
                if rng.chance(1, 2) {
                    ms += 1 + rng.below(1_000_000);
                    seq = rng.below(3);
                } else {
                    seq += 1 + rng.below(5);
                }
                entries.push(StreamEntry { id: format!("{}-{}", ms, seq), timestamp: UNIX_EPOCH, fields: fields(rng) });
            }
            DataType::Stream(entries)
        }
        // A stream as earlier versions could make it: any text as an ID,
        // in any order, repeated.
        _ => {
            const IDS: &[&str] = &["abc", "5", "007-1", "", "1-1", "1-1", "3-0", "2-0", "+4-0", "18446744073709551616-0", "a b", "x\r\n"];
            DataType::Stream(
                (0..1 + size(rng))
                    .map(|_| StreamEntry { id: rng.pick(IDS).to_string(), timestamp: UNIX_EPOCH, fields: fields(rng) })
                    .collect(),
            )
        }
    }
}

fn key(rng: &mut Rng, index: usize) -> String {
    const ODD: &[&str] = &["", " ", "key with spaces", "k\r\n", "k\0nul", "\u{e9}\u{6f22}", "\u{1}", "~"];
    if index < ODD.len() {
        ODD[index].to_string()
    } else {
        format!("{}k{}", ["a", "b", "zz", "m:"][index % 4], rng.below(1_000_000))
    }
}

/// A seeded database model: about `keys` keys of every type and size.
fn model(seed: u64, keys: usize) -> BTreeMap<String, DataType> {
    let mut rng = Rng(seed);
    let mut model = BTreeMap::new();
    for index in 0..keys {
        let key = key(&mut rng, index);
        model.insert(key, value(&mut rng));
    }
    model
}

/// Store `model` in a new format-1 database at `path`.
fn generate(path: &Path, model: &BTreeMap<String, DataType>) {
    let storage = open(path, 1);
    block_on(async {
        for (key, value) in model {
            storage.set(key, value.clone()).await.unwrap();
        }
    });
    assert_eq!(storage.format(), FormatMarker::for_new_database(1));
    close(storage);
}

/// A value in a form that compares by content: unordered types sorted,
/// scores by their bits (so that `-0` is not `0`), no stream timestamps.
#[derive(Debug, Clone, PartialEq)]
enum Canon {
    Text(String),
    List(Vec<String>),
    Set(BTreeSet<String>),
    Hash(BTreeMap<String, String>),
    ZSet(BTreeMap<String, u64>),
    Json(serde_json::Value),
    Stream(Vec<(String, BTreeMap<String, String>)>),
}

fn canon(value: &DataType) -> Canon {
    match value {
        DataType::String(text) => Canon::Text(text.clone()),
        DataType::List(items) => Canon::List(items.clone()),
        DataType::Set(members) => Canon::Set(members.iter().cloned().collect()),
        DataType::Hash(pairs) => Canon::Hash(pairs.iter().map(|(f, v)| (f.clone(), v.clone())).collect()),
        DataType::SortedSet(members) => Canon::ZSet(members.iter().map(|(m, s)| (m.clone(), s.to_bits())).collect()),
        DataType::Json(json) => Canon::Json(json.clone()),
        DataType::Stream(entries) => Canon::Stream(
            entries.iter().map(|e| (e.id.clone(), e.fields.iter().map(|(f, v)| (f.clone(), v.clone())).collect())).collect(),
        ),
    }
}

/// Every key of `model` read in full from the database at `path`, which
/// must hold exactly those keys. Also runs the format-2 checker.
fn assert_holds(path: &Path, model: &BTreeMap<String, DataType>, context: &str) {
    let storage = open(path, 1);
    if let Some(report) = storage.check().unwrap() {
        assert!(report.is_clean(), "{}: {:?}", context, report.problems);
    }
    block_on(async {
        for (key, expected) in model {
            let found = storage.get(key).await.unwrap_or_else(|e| panic!("{}: key {:?}: {}", context, key, e));
            let found = found.unwrap_or_else(|| panic!("{}: key {:?} is missing", context, key));
            assert_eq!(canon(&found), canon(expected), "{}: key {:?}", context, key);
        }
    });
    drop(storage);
    assert_eq!(digest_of(path).keys, model.len() as u64, "{}: number of keys", context);
}

/// A sink that rebuilds what it is given.
#[derive(Default)]
struct Collect {
    keys: Vec<(Vec<u8>, ValueType, Option<u64>, u64, bool)>,
    values: Vec<Vec<Owned>>,
    problems: Vec<(Vec<u8>, Problem)>,
}

#[derive(Debug, Clone, PartialEq)]
enum Owned {
    Scalar(Vec<u8>),
    Item(Vec<u8>),
    Member(Vec<u8>),
    Field(Vec<u8>, Vec<u8>),
    Scored(Vec<u8>, u64),
    Entry(Vec<u8>, Vec<(Vec<u8>, Vec<u8>)>),
}

impl ExportSink for Collect {
    fn begin_key(&mut self, info: &KeyInfo<'_>) -> Result<()> {
        self.keys.push((info.key.to_vec(), info.value_type, info.expiry_ms, info.len, info.stream_strict));
        self.values.push(Vec::new());
        Ok(())
    }

    fn element(&mut self, element: &Element<'_>) -> Result<()> {
        let owned = match element {
            Element::Scalar(bytes) => Owned::Scalar(bytes.to_vec()),
            Element::ListItem(bytes) => Owned::Item(bytes.to_vec()),
            Element::SetMember(bytes) => Owned::Member(bytes.to_vec()),
            Element::HashField { field, value } => Owned::Field(field.to_vec(), value.to_vec()),
            Element::ZsetMember { member, score } => Owned::Scored(member.to_vec(), score.to_bits()),
            Element::StreamEntry { id, fields } => {
                Owned::Entry(id.to_vec(), fields.iter().map(|(f, v)| (f.to_vec(), v.to_vec())).collect())
            }
        };
        self.values.last_mut().unwrap().push(owned);
        Ok(())
    }

    fn end_key(&mut self) -> Result<()> {
        let (_, _, _, len, _) = self.keys.last().unwrap();
        assert_eq!(*len, self.values.last().unwrap().len() as u64, "KeyInfo::len must be exact");
        Ok(())
    }

    fn problem(&mut self, key: &[u8], problem: &Problem) -> Result<()> {
        self.problems.push((key.to_vec(), problem.clone()));
        Ok(())
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// The `DataType` that exported elements stand for (stream timestamps are
/// the Unix epoch).
fn rebuilt(value_type: ValueType, elements: &[Owned]) -> DataType {
    match value_type {
        ValueType::String => match &elements[0] {
            Owned::Scalar(bytes) => DataType::String(text(bytes)),
            other => panic!("{:?}", other),
        },
        ValueType::Json => match &elements[0] {
            Owned::Scalar(bytes) => DataType::Json(serde_json::from_slice(bytes).unwrap()),
            other => panic!("{:?}", other),
        },
        ValueType::List => DataType::List(
            elements.iter().map(|e| match e { Owned::Item(b) => text(b), other => panic!("{:?}", other) }).collect(),
        ),
        ValueType::Set => DataType::Set(
            elements.iter().map(|e| match e { Owned::Member(b) => text(b), other => panic!("{:?}", other) }).collect(),
        ),
        ValueType::Hash => DataType::Hash(
            elements
                .iter()
                .map(|e| match e { Owned::Field(f, v) => (text(f), text(v)), other => panic!("{:?}", other) })
                .collect(),
        ),
        ValueType::ZSet => DataType::SortedSet(
            elements
                .iter()
                .map(|e| match e { Owned::Scored(m, bits) => (text(m), f64::from_bits(*bits)), other => panic!("{:?}", other) })
                .collect(),
        ),
        ValueType::Stream => DataType::Stream(
            elements
                .iter()
                .map(|e| match e {
                    Owned::Entry(id, fields) => StreamEntry {
                        id: text(id),
                        timestamp: UNIX_EPOCH,
                        fields: fields.iter().map(|(f, v)| (text(f), text(v))).collect(),
                    },
                    other => panic!("{:?}", other),
                })
                .collect(),
        ),
    }
}

/// Feed `value` to `sink` as a reader would, in a fixed order (members and
/// fields ascending).
fn feed(sink: &mut dyn ExportSink, key: &[u8], value: &DataType) -> Result<()> {
    let strict = |entries: &[StreamEntry]| {
        let mut last = None;
        entries.iter().all(|entry| match diskdb::storage::v2::codec::strict_stream_id(entry.id.as_bytes()) {
            Some(id) if last.is_none_or(|last| id > last) => {
                last = Some(id);
                true
            }
            _ => false,
        })
    };
    let (value_type, len, stream_strict) = match value {
        DataType::String(_) => (ValueType::String, 1, false),
        DataType::Json(_) => (ValueType::Json, 1, false),
        DataType::List(items) => (ValueType::List, items.len(), false),
        DataType::Set(members) => (ValueType::Set, members.len(), false),
        DataType::Hash(pairs) => (ValueType::Hash, pairs.len(), false),
        DataType::SortedSet(members) => (ValueType::ZSet, members.len(), false),
        DataType::Stream(entries) => (ValueType::Stream, entries.len(), strict(entries)),
    };
    sink.begin_key(&KeyInfo { key, value_type, expiry_ms: None, len: len as u64, stream_strict })?;
    match value {
        DataType::String(text) => sink.element(&Element::Scalar(text.as_bytes()))?,
        DataType::Json(json) => sink.element(&Element::Scalar(json.to_string().as_bytes()))?,
        DataType::List(items) => {
            for item in items {
                sink.element(&Element::ListItem(item.as_bytes()))?;
            }
        }
        DataType::Set(members) => {
            for member in members.iter().collect::<BTreeSet<_>>() {
                sink.element(&Element::SetMember(member.as_bytes()))?;
            }
        }
        DataType::Hash(pairs) => {
            for (field, value) in pairs.iter().collect::<BTreeMap<_, _>>() {
                sink.element(&Element::HashField { field: field.as_bytes(), value: value.as_bytes() })?;
            }
        }
        DataType::SortedSet(members) => {
            for (member, score) in members {
                sink.element(&Element::ZsetMember { member: member.as_bytes(), score: *score })?;
            }
        }
        DataType::Stream(entries) => {
            for entry in entries {
                let fields: BTreeMap<&[u8], &[u8]> = entry.fields.iter().map(|(f, v)| (f.as_bytes(), v.as_bytes())).collect();
                let fields: Vec<(&[u8], &[u8])> = fields.into_iter().collect();
                sink.element(&Element::StreamEntry { id: entry.id.as_bytes(), fields: &fields })?;
            }
        }
    }
    sink.end_key()
}

/// The digest of `model`, computed from the model alone.
fn model_digest(model: &BTreeMap<String, DataType>) -> MigrationDigest {
    let mut sink = DigestSink::new();
    for (key, value) in model {
        feed(&mut sink, key.as_bytes(), value).unwrap();
    }
    sink.digest()
}

fn refused_keys(refusals: &[Refusal]) -> Vec<Vec<u8>> {
    refusals.iter().map(|refusal| refusal.key.clone()).collect()
}

fn quiet(target: u32) -> MigrateOptions {
    MigrateOptions::to(target)
}

// ---------------------------------------------------------------------
// The digest
// ---------------------------------------------------------------------

#[test]
fn the_digest_reproduces_the_specified_vectors() {
    let mut record = Vec::new();
    digest::key_record(&mut record, b"k", ValueType::String, None);
    assert_eq!(record, hex("4b 01 6b 01 00"));
    assert_eq!(digest::record_hash(&record), 0xc607_c53a_56dd_fdd9);
    digest::element_record(&mut record, b"k", ValueType::String, 0, &Element::Scalar(b"v"));
    assert_eq!(record, hex("45 01 6b 01 00 01 76"));
    assert_eq!(digest::record_hash(&record), 0xac78_3e04_d2ec_dde6);

    // The published SipHash-2-4 vector: key 00..0f, message 00..0e.
    let key: Vec<u8> = (0u8..16).collect();
    let k0 = u64::from_le_bytes(key[..8].try_into().unwrap());
    let k1 = u64::from_le_bytes(key[8..].try_into().unwrap());
    let message: Vec<u8> = (0u8..15).collect();
    assert_eq!(digest::siphash24(k0, k1, &message), 0xa129_ca61_49be_45e5);

    // A database of that one key.
    let mut sink = DigestSink::new();
    feed(&mut sink, b"k", &DataType::String("v".to_string())).unwrap();
    let digest = sink.digest();
    assert_eq!((digest.keys, digest.elements), (1, 1));
    assert_eq!(digest.sum, 0xc607_c53a_56dd_fdd9u64.wrapping_add(0xac78_3e04_d2ec_dde6));
    assert_eq!(digest.xor, 0xc607_c53a_56dd_fdd9 ^ 0xac78_3e04_d2ec_dde6);

    // The other canonical forms, byte for byte.
    digest::key_record(&mut record, b"", ValueType::Hash, Some(0x0102_0304_0506_0708));
    assert_eq!(record, hex("4b 00 04 01 01 02 03 04 05 06 07 08"));
    digest::element_record(&mut record, b"h", ValueType::Hash, 9, &Element::HashField { field: b"f", value: b"" });
    assert_eq!(record, hex("45 01 68 04 00 01 66 00"), "a hash field has no index");
    digest::element_record(&mut record, b"l", ValueType::List, 300, &Element::ListItem(b"ab"));
    assert_eq!(record, hex("45 01 6c 02 ac 02 02 61 62"));
    digest::element_record(&mut record, b"z", ValueType::ZSet, 3, &Element::ZsetMember { member: b"m", score: -0.0 });
    assert_eq!(record, hex("45 01 7a 05 00 01 6d 7f ff ff ff ff ff ff ff"));
    let unsorted: Vec<(&[u8], &[u8])> = vec![(b"b", b"2"), (b"a", b"1")];
    digest::element_record(&mut record, b"s", ValueType::Stream, 1, &Element::StreamEntry { id: b"5-0", fields: &unsorted });
    assert_eq!(record, hex("45 01 73 07 01 03 35 2d 30 02 01 61 01 31 01 62 01 32"), "fields are sorted");
}

fn digest_of_value(value: &DataType) -> MigrationDigest {
    let mut sink = DigestSink::new();
    feed(&mut sink, b"key", value).unwrap();
    sink.digest()
}

/// Deliver the elements of one key in the order given.
fn digest_in_order(value_type: ValueType, elements: &[Element<'_>]) -> MigrationDigest {
    let mut sink = DigestSink::new();
    sink.begin_key(&KeyInfo { key: b"key", value_type, expiry_ms: None, len: elements.len() as u64, stream_strict: false })
        .unwrap();
    for element in elements {
        sink.element(element).unwrap();
    }
    sink.end_key().unwrap();
    sink.digest()
}

#[test]
fn the_digest_depends_on_order_exactly_where_the_data_does() {
    let (a, b, c): (&[u8], &[u8], &[u8]) = (b"a", b"b", b"c");

    // Unordered types: any delivery order gives the same digest.
    let set = [Element::SetMember(a), Element::SetMember(b), Element::SetMember(c)];
    let set_reordered = [Element::SetMember(c), Element::SetMember(a), Element::SetMember(b)];
    assert_eq!(digest_in_order(ValueType::Set, &set), digest_in_order(ValueType::Set, &set_reordered));
    let hash = [Element::HashField { field: a, value: b }, Element::HashField { field: c, value: a }];
    let hash_reordered = [hash[1], hash[0]];
    assert_eq!(digest_in_order(ValueType::Hash, &hash), digest_in_order(ValueType::Hash, &hash_reordered));
    // A sorted set's order follows from its (score, member) pairs, so the
    // delivery order does not matter either, but every score does.
    let zset = [Element::ZsetMember { member: a, score: 1.0 }, Element::ZsetMember { member: b, score: 1.0 }];
    let zset_reordered = [zset[1], zset[0]];
    assert_eq!(digest_in_order(ValueType::ZSet, &zset), digest_in_order(ValueType::ZSet, &zset_reordered));
    let zset_swapped_scores = [Element::ZsetMember { member: a, score: 2.0 }, Element::ZsetMember { member: b, score: 1.0 }];
    assert_ne!(digest_in_order(ValueType::ZSet, &zset), digest_in_order(ValueType::ZSet, &zset_swapped_scores));
    let zero = [Element::ZsetMember { member: a, score: 0.0 }];
    let minus_zero = [Element::ZsetMember { member: a, score: -0.0 }];
    assert_ne!(digest_in_order(ValueType::ZSet, &zero), digest_in_order(ValueType::ZSet, &minus_zero));

    // Ordered types: the same elements in another order are another value.
    let list = [Element::ListItem(a), Element::ListItem(b), Element::ListItem(c)];
    let list_reversed = [Element::ListItem(c), Element::ListItem(b), Element::ListItem(a)];
    let list_rotated = [Element::ListItem(b), Element::ListItem(c), Element::ListItem(a)];
    assert_ne!(digest_in_order(ValueType::List, &list), digest_in_order(ValueType::List, &list_reversed));
    assert_ne!(digest_in_order(ValueType::List, &list), digest_in_order(ValueType::List, &list_rotated));
    // A repeated item counts each time.
    assert_ne!(
        digest_in_order(ValueType::List, &[Element::ListItem(a), Element::ListItem(a)]),
        digest_in_order(ValueType::List, &[Element::ListItem(a)])
    );
    let no_fields: [(&[u8], &[u8]); 0] = [];
    let one_field: [(&[u8], &[u8]); 1] = [(a, b)];
    let stream =
        [Element::StreamEntry { id: b"1-0", fields: &one_field }, Element::StreamEntry { id: b"2-0", fields: &no_fields }];
    let stream_reordered = [stream[1], stream[0]];
    assert_ne!(digest_in_order(ValueType::Stream, &stream), digest_in_order(ValueType::Stream, &stream_reordered));
    // A field moved from one entry to the next.
    let stream_moved =
        [Element::StreamEntry { id: b"1-0", fields: &no_fields }, Element::StreamEntry { id: b"2-0", fields: &one_field }];
    assert_ne!(digest_in_order(ValueType::Stream, &stream), digest_in_order(ValueType::Stream, &stream_moved));
    // The fields of one entry are unordered.
    let two: [(&[u8], &[u8]); 2] = [(a, b), (c, a)];
    let two_reordered: [(&[u8], &[u8]); 2] = [(c, a), (a, b)];
    assert_eq!(
        digest_in_order(ValueType::Stream, &[Element::StreamEntry { id: b"1-0", fields: &two }]),
        digest_in_order(ValueType::Stream, &[Element::StreamEntry { id: b"1-0", fields: &two_reordered }])
    );

    // Everything else that is content changes it: the type, the key, an
    // expiry, an empty collection against no key at all, where a boundary
    // between two byte strings lies.
    let text = digest_of_value(&DataType::String("v".to_string()));
    assert_ne!(text, digest_of_value(&DataType::Json(serde_json::json!("v"))));
    assert_ne!(digest_of_value(&DataType::List(vec![])), digest_of_value(&DataType::Set(HashSet::new())));
    assert_ne!(digest_of_value(&DataType::List(vec![])), MigrationDigest::default());
    assert_ne!(
        digest_of_value(&DataType::List(vec!["ab".to_string(), "c".to_string()])),
        digest_of_value(&DataType::List(vec!["a".to_string(), "bc".to_string()]))
    );
    assert_ne!(
        digest_in_order(ValueType::Hash, &[Element::HashField { field: b"ab", value: b"c" }]),
        digest_in_order(ValueType::Hash, &[Element::HashField { field: b"a", value: b"bc" }])
    );
    let mut with_expiry = DigestSink::new();
    with_expiry
        .begin_key(&KeyInfo { key: b"key", value_type: ValueType::String, expiry_ms: Some(7), len: 1, stream_strict: false })
        .unwrap();
    with_expiry.element(&Element::Scalar(b"v")).unwrap();
    assert_ne!(with_expiry.digest(), text);

    // Keys are a set: the digest of a database does not depend on the
    // order its keys are read in.
    let model = model(11, 40);
    let mut backwards = DigestSink::new();
    for (key, value) in model.iter().rev() {
        feed(&mut backwards, key.as_bytes(), value).unwrap();
    }
    assert_eq!(backwards.digest(), model_digest(&model));
}

// ---------------------------------------------------------------------
// The format-1 reader and writer against bincode
// ---------------------------------------------------------------------

fn read_v1(key: &[u8], bytes: &[u8]) -> Collect {
    let mut collect = Collect::default();
    v1_reader::export_value(key, bytes, &mut collect).unwrap();
    collect
}

#[test]
fn the_format1_reader_decodes_exact_bincode_bytes() {
    // One value of each type, written out by hand.
    let cases: Vec<(&str, DataType)> = vec![
        ("00000000 0200000000000000 6869", DataType::String("hi".to_string())),
        ("00000000 0000000000000000", DataType::String(String::new())),
        ("01000000 0200000000000000 0100000000000000 61 0000000000000000", DataType::List(vec!["a".to_string(), String::new()])),
        ("02000000 0100000000000000 0100000000000000 6d", DataType::Set(["m".to_string()].into_iter().collect())),
        (
            "03000000 0100000000000000 0100000000000000 66 0200000000000000 7676",
            DataType::Hash([("f".to_string(), "vv".to_string())].into_iter().collect()),
        ),
        (
            "04000000 0200000000000000 0100000000000000 61 000000000000f83f 0100000000000000 62 0000000000000080",
            DataType::SortedSet([("a".to_string(), 1.5), ("b".to_string(), -0.0)].into_iter().collect()),
        ),
        ("05000000 0700000000000000 7b2261223a317d", DataType::Json(serde_json::json!({"a": 1}))),
        (
            "06000000 0100000000000000 0300000000000000 352d30 0500000000000000 00ca9a3b \
             0100000000000000 0100000000000000 66 0100000000000000 76",
            DataType::Stream(vec![StreamEntry {
                id: "5-0".to_string(),
                timestamp: UNIX_EPOCH + Duration::new(5, 1_000_000_000 - 1) + Duration::from_nanos(1),
                fields: [("f".to_string(), "v".to_string())].into_iter().collect(),
            }]),
        ),
    ];
    for (bytes, value) in cases {
        let bytes = hex(bytes);
        // The bytes are what bincode reads (and, where the order is fixed, writes).
        let decoded: DataType = bincode::deserialize(&bytes).unwrap();
        assert_eq!(canon(&decoded), canon(&value));
        if !matches!(value, DataType::Stream(_)) {
            assert_eq!(bincode::serialize(&value).unwrap(), bytes);
        }
        let collect = read_v1(b"key", &bytes);
        assert!(collect.problems.is_empty(), "{:?}", collect.problems);
        assert_eq!(collect.keys.len(), 1);
        assert_eq!(collect.keys[0].0, b"key");
        assert_eq!(collect.keys[0].2, None, "format 1 has no expiry");
        assert_eq!(canon(&rebuilt(collect.keys[0].1, &collect.values[0])), canon(&value));
    }
}

#[test]
fn the_format1_reader_agrees_with_bincode_on_random_values() {
    let mut rng = Rng(2024);
    let mut strict_streams = 0;
    let mut freeform_streams = 0;
    for round in 0..600 {
        let mut value = value(&mut rng);
        if let DataType::Stream(entries) = &mut value {
            for entry in entries.iter_mut() {
                entry.timestamp = UNIX_EPOCH + Duration::new(rng.below(4_000_000_000), rng.below(1_000_000_000) as u32);
            }
        }
        let bytes = bincode::serialize(&value).unwrap();
        // Trailing bytes are tolerated, as bincode tolerates them.
        let mut padded = bytes.clone();
        padded.extend_from_slice(&[0xde, 0xad]);
        for bytes in [&bytes, &padded] {
            let collect = read_v1(b"k", bytes);
            assert!(collect.problems.is_empty(), "round {}: {:?}", round, collect.problems);
            let (_, value_type, _, len, strict) = collect.keys[0].clone();
            assert_eq!(len, collect.values[0].len() as u64);
            assert_eq!(canon(&rebuilt(value_type, &collect.values[0])), canon(&value), "round {}", round);
            if let DataType::Stream(entries) = &value {
                // `stream_strict` is exactly "every ID canonical and above the one before".
                let mut last = None;
                let expected = entries.iter().all(|entry| {
                    match diskdb::storage::v2::codec::strict_stream_id(entry.id.as_bytes()) {
                        Some(id) if last.is_none_or(|last| id > last) => {
                            last = Some(id);
                            true
                        }
                        _ => false,
                    }
                });
                assert_eq!(strict, expected, "round {}", round);
                if strict {
                    strict_streams += 1;
                } else {
                    freeform_streams += 1;
                }
            }
        }
    }
    assert!(strict_streams > 20 && freeform_streams > 20, "{} {}", strict_streams, freeform_streams);
}

#[test]
fn the_format1_reader_accepts_damaged_bytes_exactly_when_bincode_does_and_never_panics() {
    let mut rng = Rng(77);
    let mut accepted = 0;
    let mut rejected = 0;
    for round in 0..4000 {
        let value = value(&mut rng);
        let mut bytes = bincode::serialize(&value).unwrap();
        match rng.below(6) {
            0 => bytes.truncate(rng.below(bytes.len() as u64 + 1) as usize),
            1 => {
                let at = rng.below(bytes.len() as u64) as usize;
                bytes[at] ^= 1 << rng.below(8);
            }
            2 => {
                let at = rng.below(bytes.len() as u64) as usize;
                bytes[at] = rng.next() as u8;
            }
            3 => {
                // Damage near the front: the tag and the first counts.
                let at = rng.below(bytes.len().min(24) as u64) as usize;
                bytes[at] = rng.next() as u8;
            }
            4 => bytes = (0..rng.below(40)).map(|_| rng.next() as u8).collect(),
            _ => {
                let at = rng.below(bytes.len() as u64 + 1) as usize;
                bytes.insert(at, rng.next() as u8);
            }
        }
        let by_bincode = bincode::deserialize::<DataType>(&bytes);
        let mut collect = Collect::default();
        v1_reader::export_value(b"k", &bytes, &mut collect).unwrap();
        match by_bincode {
            Ok(expected) => {
                assert!(collect.problems.is_empty(), "round {}: bincode reads {:02x?} and the reader says {:?}", round, bytes, collect.problems);
                assert_eq!(canon(&rebuilt(collect.keys[0].1, &collect.values[0])), canon(&expected), "round {}", round);
                accepted += 1;
            }
            Err(error) => {
                assert_eq!(collect.problems.len(), 1, "round {}: bincode refuses {:02x?} ({}) and the reader accepts it", round, bytes, error);
                assert!(collect.keys.is_empty(), "nothing of a damaged value is exported");
                assert!(matches!(collect.problems[0].1, Problem::Corrupt(_)));
                rejected += 1;
            }
        }
    }
    assert!(accepted > 300 && rejected > 1000, "{} accepted, {} rejected", accepted, rejected);

    // Out-of-range entry times, which serde refuses.
    for (seconds, nanos) in [(u64::MAX, 1_000_000_000u32), (u64::MAX, 0), (u64::MAX / 2, 5)] {
        let mut bytes = hex("06000000 0100000000000000 0100000000000000 78");
        bytes.extend_from_slice(&seconds.to_le_bytes());
        bytes.extend_from_slice(&nanos.to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());
        let by_bincode = bincode::deserialize::<DataType>(&bytes).is_ok();
        let mut collect = Collect::default();
        v1_reader::export_value(b"k", &bytes, &mut collect).unwrap();
        assert_eq!(collect.problems.is_empty(), by_bincode, "{} {}", seconds, nanos);
    }
}

fn encode_v1(value: &DataType) -> Vec<u8> {
    let mut encoder = V1Encoder::new(u64::MAX);
    feed(&mut encoder, b"key", value).unwrap();
    encoder.value().to_vec()
}

#[test]
fn the_format1_writer_writes_what_bincode_reads() {
    // Byte for byte where bincode's own output is determined.
    let exact = [
        DataType::String("hi".to_string()),
        DataType::String(String::new()),
        DataType::List(vec!["a".to_string(), String::new(), "a b\r\n\0".to_string()]),
        DataType::List(vec![]),
        DataType::Set(["m".to_string()].into_iter().collect()),
        DataType::Set(HashSet::new()),
        DataType::Hash([("f".to_string(), "vv".to_string())].into_iter().collect()),
        DataType::SortedSet([("a".to_string(), 1.5), ("b".to_string(), -0.0), ("".to_string(), f64::INFINITY)].into_iter().collect()),
        DataType::Json(serde_json::json!({"a": [1, null, "x"], "b": {"c": 2.5}})),
        DataType::Stream(vec![]),
        DataType::Stream(vec![
            StreamEntry { id: "5-0".to_string(), timestamp: UNIX_EPOCH + Duration::from_millis(5), fields: HashMap::new() },
            StreamEntry {
                id: "1700000000123-7".to_string(),
                timestamp: UNIX_EPOCH + Duration::from_millis(1_700_000_000_123),
                fields: [("temp".to_string(), "21".to_string())].into_iter().collect(),
            },
            // Not canonical: its time is the epoch.
            StreamEntry { id: "abc".to_string(), timestamp: UNIX_EPOCH, fields: HashMap::new() },
            StreamEntry { id: "007-1".to_string(), timestamp: UNIX_EPOCH, fields: HashMap::new() },
        ]),
    ];
    for value in &exact {
        assert_eq!(encode_v1(value), bincode::serialize(value).unwrap(), "{:?}", value);
    }

    // And as a value for everything the generator makes.
    let mut rng = Rng(5);
    for _ in 0..500 {
        let value = value(&mut rng);
        let bytes = encode_v1(&value);
        let decoded: DataType = bincode::deserialize(&bytes).unwrap();
        assert_eq!(canon(&decoded), canon(&value));
        // The size the refusal check computes is the size written.
        let mut checker = migrate::refuse::RefusalChecker::new(1, bytes.len() as u64);
        feed(&mut checker, b"key", &value).unwrap();
        assert!(checker.refusals().is_empty(), "a value of exactly the limit is accepted");
        let mut checker = migrate::refuse::RefusalChecker::new(1, bytes.len() as u64 - 1);
        feed(&mut checker, b"key", &value).unwrap();
        assert_eq!(
            checker.refusals()[0].reasons,
            vec![RefusalReason::TooLarge { bytes: bytes.len() as u64, limit: bytes.len() as u64 - 1 }]
        );
    }
    assert_eq!(v1_value_len(ValueType::List, &[Element::ListItem(b"ab")]), 4 + 8 + 8 + 2);

    // What format 1 cannot hold is an error from the writer too.
    let mut encoder = V1Encoder::new(30);
    let too_long = feed(&mut encoder, b"key", &DataType::String("x".repeat(19))).unwrap_err().to_string();
    assert!(too_long.contains("larger than 30 bytes") && too_long.contains("\"key\""), "{}", too_long);
    feed(&mut encoder, b"key", &DataType::String("x".repeat(18))).unwrap();
    let info = KeyInfo { key: b"key", value_type: ValueType::Set, expiry_ms: Some(1), len: 0, stream_strict: false };
    assert!(V1Encoder::new(100).begin_key(&info).unwrap_err().to_string().contains("expiry"));
    let info = KeyInfo { key: b"k\xff", value_type: ValueType::Set, expiry_ms: None, len: 0, stream_strict: false };
    assert!(V1Encoder::new(100).begin_key(&info).unwrap_err().to_string().contains("UTF-8"));
    let mut encoder = V1Encoder::new(100);
    encoder.begin_key(&KeyInfo { key: b"k", value_type: ValueType::Set, expiry_ms: None, len: 1, stream_strict: false }).unwrap();
    assert!(encoder.element(&Element::SetMember(b"\xff")).unwrap_err().to_string().contains("UTF-8"));
    // A count that the elements do not match.
    let mut encoder = V1Encoder::new(100);
    encoder.begin_key(&KeyInfo { key: b"k", value_type: ValueType::Set, expiry_ms: None, len: 2, stream_strict: false }).unwrap();
    encoder.element(&Element::SetMember(b"a")).unwrap();
    assert!(encoder.end_key().unwrap_err().to_string().contains("announced 2 elements and delivered 1"));
}

// ---------------------------------------------------------------------
// Round trips
// ---------------------------------------------------------------------

fn round_trip(seed: u64, keys: usize, entries: usize, bytes: usize) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let model = model(seed, keys);
    generate(&path, &model);
    let expected = model_digest(&model);
    assert_eq!(digest_of(&path), expected, "the generated database");
    assert_holds(&path, &model, "generated");
    let original = snapshot(&path);

    let mut to2 = quiet(2);
    to2.inline_max_entries = entries;
    to2.inline_max_bytes = bytes;
    let mut backups = Vec::new();
    for (hop, target) in [2u32, 1, 2].into_iter().enumerate() {
        let before = snapshot(&path);
        let options = if target == 2 { to2.clone() } else { quiet(1) };

        // `check_only` reads and changes nothing.
        let checked = migrate(&path, &MigrateOptions { check_only: true, ..options.clone() }).unwrap();
        assert_eq!(checked.status, MigrationStatus::CheckPassed);
        assert_eq!(checked.digest, expected);
        assert_eq!(snapshot(&path), before);
        assert_eq!(names(dir.path()).len(), 1 + hop);

        let report = migrate(&path, &options).unwrap();
        assert_eq!(report.status, MigrationStatus::Migrated, "hop {}", hop);
        assert_eq!(report.source_format, Some(3 - target));
        assert_eq!(report.digest, expected, "hop {}: digest of the source", hop);
        assert_eq!(report.digest.keys, model.len() as u64);
        assert!(report.refusals.is_empty() && report.warnings.is_empty(), "{:?}", report.warnings);

        // The new database: its marker, its digest, every key.
        assert_eq!(marker_of(&path), Some(FormatMarker::for_new_database(target)));
        assert_eq!(digest_of(&path), expected, "hop {}: digest of the destination", hop);
        assert_holds(&path, &model, &format!("hop {} to format {}", hop, target));

        // The old one, kept whole under its new name.
        let backup = report.backup.clone().unwrap();
        let name = backup.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(&format!("db.pre-migration-v{}-", 3 - target)), "{}", name);
        assert_eq!(snapshot(&backup), before, "hop {}: the source is byte for byte what it was", hop);
        backups.push(backup);
        assert!(!migrating(&path).exists());
    }
    assert_eq!(snapshot(&backups[0]), original);
    assert_eq!(names(dir.path()).len(), 4, "the database and three backups: {:?}", names(dir.path()));

    // Asking again for the format it has does nothing.
    let before = snapshot(&path);
    let again = migrate(&path, &to2).unwrap();
    assert_eq!(again.status, MigrationStatus::AlreadyInFormat);
    assert_eq!(snapshot(&path), before);
}

#[test]
fn a_generated_database_survives_1_2_1_2_with_the_default_thresholds() {
    round_trip(1, 220, 128, 4096);
}

#[test]
fn a_generated_database_survives_1_2_1_2_with_small_thresholds() {
    round_trip(2, 220, 4, 64);
    // Everything per element that can be, and everything inline.
    round_trip(3, 60, 0, 0);
    round_trip(4, 60, usize::MAX, usize::MAX);
}

/// What each table file of a database directory says it was written
/// with: the `rocksdb.prefix.extractor.name` of its properties block, by
/// file name. The properties block of a table file is not compressed; an
/// entry is the end of the property's name (the start it shares with the
/// name before it is left out) followed by the value.
fn extractors_of_table_files(path: &Path) -> BTreeMap<String, String> {
    const NAME: &[u8] = b"prefix.extractor.name";
    let mut found = BTreeMap::new();
    for (name, bytes) in snapshot(path) {
        if !name.ends_with(".sst") {
            continue;
        }
        let at = bytes.windows(NAME.len()).rposition(|window| window == NAME);
        let at = at.unwrap_or_else(|| panic!("{} has no prefix extractor property", name));
        let value: Vec<u8> = bytes[at + NAME.len()..]
            .iter()
            .copied()
            .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'.')
            .collect();
        found.insert(name, String::from_utf8(value).unwrap());
    }
    found
}

/// The `prefix_extractor` line of the newest `OPTIONS-*` file in a
/// database directory: what the last process to open it for writing
/// opened it with.
fn extractor_in_options_file(path: &Path) -> String {
    let newest = names(path).into_iter().filter(|name| name.starts_with("OPTIONS-")).max().expect("an OPTIONS file");
    let text = std::fs::read_to_string(path.join(newest)).unwrap();
    let line = text.lines().map(str::trim).find(|line| line.starts_with("prefix_extractor=")).expect("a prefix_extractor line");
    line["prefix_extractor=".len()..].to_string()
}

/// A migration to format 2 creates its destination with the prefix
/// extractor a format-2 server opens it with, so every table file of the
/// new copy has its prefix filter from the start. A migration to format 1
/// creates its destination as it always did. The digest is the same at
/// every hop.
#[test]
fn a_migration_to_format_2_writes_table_files_with_the_prefix_extractor() {
    for (entries, bytes) in [(128, 4096), (4, 64)] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let model = model(7, 160);
        generate(&path, &model);
        let expected = model_digest(&model);
        assert_eq!(digest_of(&path), expected);
        let written_by_the_server = extractors_of_table_files(&path);
        assert!(!written_by_the_server.is_empty());
        assert!(written_by_the_server.values().all(|name| name == "nullptr"), "{:?}", written_by_the_server);

        let mut to2 = quiet(2);
        to2.inline_max_entries = entries;
        to2.inline_max_bytes = bytes;
        for (hop, target) in [2u32, 1, 2, 1].into_iter().enumerate() {
            let options = if target == 2 { to2.clone() } else { quiet(1) };
            let report = migrate(&path, &options).unwrap();
            assert_eq!(report.status, MigrationStatus::Migrated, "hop {}", hop);
            assert_eq!(report.digest, expected, "hop {}", hop);
            // Before any server opens the new copy: what the migration
            // itself wrote.
            let wanted = if target == 2 { keys::PREFIX_EXTRACTOR_NAME } else { "nullptr" };
            let files = extractors_of_table_files(&path);
            assert!(!files.is_empty(), "hop {}", hop);
            assert!(files.values().all(|name| name == wanted), "hop {} to format {}: {:?}", hop, target, files);
            assert_eq!(extractor_in_options_file(&path), wanted, "hop {} to format {}", hop, target);
            assert_eq!(marker_of(&path), Some(FormatMarker::for_new_database(target)));
            assert_eq!(digest_of(&path), expected, "hop {}: digest of the destination", hop);
            // A server with the default settings reads all of it, with
            // prefix seeks where the format has them.
            assert_holds(&path, &model, &format!("hop {} to format {}", hop, target));
            assert_eq!(digest_of(&path), expected, "hop {}: after a server had it open", hop);
        }
        if entries == 4 {
            // The format-2 copies held per-element collections, or the
            // extractor would have had nothing to do.
            let again = migrate(&path, &to2).unwrap();
            assert_eq!(again.status, MigrationStatus::Migrated);
            let storage = open(&path, 2);
            let report = storage.check().unwrap().expect("a format-2 database");
            assert!(report.per_element_collections >= 20, "{}", report.per_element_collections);
            drop(storage);
        }
    }
}

#[test]
fn empty_and_unmarked_databases_migrate() {
    let dir = TempDir::new().unwrap();

    // No keys at all, there and back.
    let empty = dir.path().join("empty");
    close(open(&empty, 1));
    for target in [2u32, 1, 2] {
        let report = migrate(&empty, &quiet(target)).unwrap();
        assert_eq!(report.status, MigrationStatus::Migrated);
        assert_eq!(report.digest, MigrationDigest::default());
        assert_eq!(marker_of(&empty), Some(FormatMarker::for_new_database(target)));
        let outcome = check_database(&empty).unwrap();
        assert!(outcome.is_clean() && outcome.format == target, "{:?}", outcome);
    }
    // A new collection in the migrated database gets a collection ID.
    let storage = open(&empty, 1);
    block_on(storage.set("big", DataType::List((0..500).map(|n| n.to_string()).collect()))).unwrap();
    assert!(storage.check().unwrap().unwrap().is_clean());
    close(storage);

    // Data from before the format marker existed: bincode values and no
    // marker. It is format 1, and it is not stamped by being read.
    let unmarked = dir.path().join("unmarked");
    let db = rocksdb::DB::open_default(&unmarked).unwrap();
    db.put(b"old", bincode::serialize(&DataType::String("value".to_string())).unwrap()).unwrap();
    db.put(b"old-list", bincode::serialize(&DataType::List(vec!["a".to_string()])).unwrap()).unwrap();
    db.flush().unwrap();
    drop(db);
    assert_eq!(marker_of(&unmarked), None);
    let before = snapshot(&unmarked);
    let outcome = check_database(&unmarked).unwrap();
    assert_eq!((outcome.marker, outcome.format, outcome.digest.keys), (None, 1, 2));
    assert_eq!(migrate(&unmarked, &quiet(1)).unwrap().status, MigrationStatus::AlreadyInFormat);
    assert_eq!(snapshot(&unmarked), before);
    let report = migrate(&unmarked, &quiet(2)).unwrap();
    assert_eq!((report.status, report.source_format, report.digest.keys), (MigrationStatus::Migrated, Some(1), 2));
    assert_eq!(snapshot(&report.backup.unwrap()), before);
    let storage = open(&unmarked, 1);
    assert_eq!(storage.format(), FormatMarker::for_new_database(2));
    assert_eq!(block_on(storage.get("old")).unwrap(), Some(DataType::String("value".to_string())));
    close(storage);

    // A database newer than this binary migrates, and one that is the
    // unfinished destination of a migration, are not sources.
    let newer = dir.path().join("newer");
    close(open(&newer, 2));
    plant(&newer, &[(b"\x00diskdb\x00format", FormatMarker { format_version: 3, min_reader_version: 2 }.encode().to_vec())]);
    let error = migrate(&newer, &quiet(1)).unwrap_err().to_string();
    assert!(error.contains("written by a newer DiskDB"), "{}", error);
    plant(&newer, &[(b"\x00diskdb\x00format", swap::in_progress_marker(2).encode().to_vec())]);
    let error = migrate(&newer, &quiet(1)).unwrap_err().to_string();
    assert!(error.contains("unfinished destination of a migration"), "{}", error);
    assert_eq!(names(dir.path()).iter().filter(|name| name.starts_with("newer")).count(), 1);

    assert!(migrate(&empty, &quiet(3)).unwrap_err().to_string().contains("expected 1 or 2"));
}

/// The raw records of a database.
fn records(path: &Path) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let db = rocksdb::DB::open_for_read_only(&rocksdb::Options::default(), path, false).unwrap();
    db.iterator(rocksdb::IteratorMode::Start).map(|entry| entry.unwrap()).map(|(k, v)| (k.to_vec(), v.to_vec())).collect()
}

#[test]
fn the_writer_chooses_the_encoding_the_engine_would() {
    // The same values stored by the format-2 engine and written by a
    // migration give the same records, under either threshold setting.
    for (entries, bytes) in [(128usize, 4096usize), (4, 64)] {
        let dir = TempDir::new().unwrap();
        let model = model(21, 120);
        let migrated = dir.path().join("migrated");
        generate(&migrated, &model);
        let mut options = quiet(2);
        options.inline_max_entries = entries;
        options.inline_max_bytes = bytes;
        assert_eq!(migrate(&migrated, &options).unwrap().status, MigrationStatus::Migrated);

        let direct = dir.path().join("direct");
        let storage_options = StorageOptions {
            sync_mode: SyncMode::No,
            new_database_format: 2,
            inline_max_entries: entries,
            inline_max_bytes: bytes,
            ..StorageOptions::default()
        };
        let storage = Arc::new(RocksDBStorage::with_options(&direct, &storage_options).unwrap());
        block_on(async {
            for (key, value) in &model {
                storage.set(key, value.clone()).await.unwrap();
            }
        });
        close(storage);

        // Collection IDs are handed out in a different order (key order
        // against insertion order, which here is the same), so compare
        // through them: the headers' kinds and every inline record.
        let migrated = records(&migrated);
        let direct = records(&direct);
        let mut per_element = 0;
        for key in model.keys() {
            let (ours, theirs) = (&migrated[key.as_bytes()], &direct[key.as_bytes()]);
            assert_eq!(ours[..2], theirs[..2], "key {:?}: kind and flags", key);
            if ours[0] & 0x0f == 2 {
                per_element += 1;
            } else {
                assert_eq!(ours, theirs, "key {:?}: the inline record", key);
            }
        }
        assert_eq!(migrated.len(), direct.len(), "the same number of records");
        assert!(per_element > 5, "{}", per_element);
        // The model is inserted in key order, so even the IDs agree, and
        // with them every record but the high-water mark of the IDs: the
        // engine reserves IDs in blocks, the migration knows the last one.
        for (key, value) in &migrated {
            if key != keys::NEXT_CID_KEY {
                assert_eq!(Some(value), direct.get(key), "record {:02x?}", key);
            }
        }
        assert_eq!(migrated[keys::NEXT_CID_KEY], encode_next_cid(per_element as u64 + 1));
    }
}

#[test]
fn legacy_streams_become_freeform_inline_streams_and_come_back_unchanged() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let entry = |id: &str, n: usize| StreamEntry {
        id: id.to_string(),
        timestamp: UNIX_EPOCH,
        fields: [("n".to_string(), n.to_string())].into_iter().collect(),
    };
    let mut model = BTreeMap::new();
    // Far larger than any inline threshold, and not canonical: one bad ID.
    let mut big: Vec<StreamEntry> = (1..=500).map(|n| entry(&format!("{}-0", n), n)).collect();
    big.insert(250, entry("abc", 0));
    model.insert("big-legacy".to_string(), DataType::Stream(big));
    // Out of order, repeated, non-canonical spellings, empty.
    model.insert(
        "odd".to_string(),
        DataType::Stream(vec![entry("5", 1), entry("007-1", 2), entry("3-0", 3), entry("3-0", 4), entry("", 5), entry("2-0", 6)]),
    );
    // A canonical stream of the same size goes per element.
    model.insert("big-strict".to_string(), DataType::Stream((1..=500).map(|n| entry(&format!("{}-0", n), n)).collect()));
    generate(&path, &model);
    let expected = model_digest(&model);

    assert_eq!(migrate(&path, &quiet(2)).unwrap().digest, expected);
    let raw = records(&path);
    assert_eq!(raw[&b"big-legacy"[..]][..2], [0x71, 0x02], "inline, FREEFORM");
    assert_eq!(raw[&b"odd"[..]][..2], [0x71, 0x02]);
    assert_eq!(raw[&b"big-strict"[..]][..2], [0x72, 0x00], "per element");
    assert_holds(&path, &model, "format 2");

    // The legacy read rules hold on the migrated stream.
    let storage = open(&path, 1);
    let executor = diskdb::commands::CommandExecutor::new(storage.clone());
    let reply = block_on(executor.execute(diskdb::protocol::Request::XRange {
        key: "odd".to_string(),
        start: "-".to_string(),
        end: "+".to_string(),
        count: None,
    }))
    .unwrap();
    let ids: Vec<String> = match reply {
        diskdb::protocol::Response::Array(items) => items
            .into_iter()
            .step_by(3)
            .map(|item| match item {
                diskdb::protocol::Response::String(Some(id)) => id,
                other => panic!("{:?}", other),
            })
            .collect(),
        other => panic!("{:?}", other),
    };
    // The ID that does not parse first, then ascending numeric order,
    // equal IDs in stored order, each with its stored text.
    assert_eq!(ids, ["", "2-0", "3-0", "3-0", "5", "007-1"]);
    drop(executor);
    close(storage);

    assert_eq!(migrate(&path, &quiet(1)).unwrap().digest, expected);
    assert_holds(&path, &model, "back in format 1");
    assert_eq!(migrate(&path, &quiet(2)).unwrap().digest, expected);
    assert_holds(&path, &model, "format 2 again");
}

// ---------------------------------------------------------------------
// The real server
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Reply {
    Simple(String),
    Error(String),
    Integer(i64),
    Bulk(Option<Vec<u8>>),
    Array(Vec<Reply>),
}

struct Client {
    reader: BufReader<TcpStream>,
}

impl Client {
    fn connect(port: u16) -> Client {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        Client { reader: BufReader::new(stream) }
    }

    fn call(&mut self, arguments: &[&[u8]]) -> Reply {
        let mut request = format!("*{}\r\n", arguments.len()).into_bytes();
        for argument in arguments {
            request.extend_from_slice(format!("${}\r\n", argument.len()).as_bytes());
            request.extend_from_slice(argument);
            request.extend_from_slice(b"\r\n");
        }
        self.reader.get_mut().write_all(&request).unwrap();
        self.read()
    }

    fn read(&mut self) -> Reply {
        let mut line = Vec::new();
        self.reader.read_until(b'\n', &mut line).unwrap();
        assert!(line.ends_with(b"\r\n"), "{:?}", line);
        let rest = String::from_utf8(line[1..line.len() - 2].to_vec()).unwrap();
        match line[0] {
            b'+' => Reply::Simple(rest),
            b'-' => Reply::Error(rest),
            b':' => Reply::Integer(rest.parse().unwrap()),
            b'$' => match rest.parse::<i64>().unwrap() {
                -1 => Reply::Bulk(None),
                len => {
                    let mut bytes = vec![0u8; len as usize + 2];
                    self.reader.read_exact(&mut bytes).unwrap();
                    bytes.truncate(len as usize);
                    Reply::Bulk(Some(bytes))
                }
            },
            b'*' => match rest.parse::<i64>().unwrap() {
                -1 => Reply::Bulk(None),
                len => Reply::Array((0..len).map(|_| self.read()).collect()),
            },
            other => panic!("unexpected reply type {:?}", other as char),
        }
    }
}

struct Server {
    child: Child,
    port: u16,
}

impl Server {
    fn command(path: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
        command
            .env("DISKDB_PATH", path)
            .env("DISKDB_PORT", "0")
            .env("DISKDB_SYNC", "no")
            .env_remove("DISKDB_STORAGE_FORMAT")
            .env_remove("DISKDB_BIND")
            .env_remove("DISKDB_TCP")
            .env_remove("DISKDB_UNIX_SOCKET")
            .env_remove("DISKDB_UNIX_SOCKET_PERM")
            .env_remove("DISKDB_USE_TLS")
            .env_remove("DISKDB_PASSWORD")
            .env_remove("DISKDB_PASSWORD_FILE")
            .env_remove("DISKDB_BACKUP_PATH")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn start(path: &Path) -> Server {
        let mut child = Server::command(path).spawn().unwrap();
        let port = common::wait_for_tcp_port(&mut child, DEADLINE);
        Server { child, port }
    }

    fn client(&self) -> Client {
        Client::connect(self.port)
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start the server on `path` and expect it to refuse: its exit status
/// and what it wrote to standard error.
fn server_refuses(path: &Path) -> String {
    let mut child = Server::command(path).spawn().unwrap();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the server started on {} instead of refusing", path.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stderr = String::new();
    child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    assert_eq!(status.code(), Some(1), "{}", stderr);
    stderr
}

fn bulk(reply: &Reply) -> Vec<u8> {
    match reply {
        Reply::Bulk(Some(bytes)) => bytes.clone(),
        other => panic!("not a bulk string: {:?}", other),
    }
}

/// The replies that describe a key in full, in a form that does not
/// depend on the order format 1 happens to return unordered things in.
fn describe(client: &mut Client, key: &str, value: &DataType) -> Vec<(String, Reply)> {
    let k = key.as_bytes();
    let mut replies = vec![
        ("TYPE".to_string(), client.call(&[b"TYPE", k])),
        ("EXISTS".to_string(), client.call(&[b"EXISTS", k])),
    ];
    let mut add = |name: &str, reply: Reply| replies.push((name.to_string(), reply));
    let sorted = |reply: Reply, width: usize| match reply {
        Reply::Array(items) => {
            let mut groups: Vec<Vec<Reply>> = items.chunks(width).map(|chunk| chunk.to_vec()).collect();
            groups.sort_by_key(|group| group.iter().map(bulk).collect::<Vec<_>>());
            Reply::Array(groups.into_iter().flatten().collect())
        }
        other => other,
    };
    match value {
        DataType::String(_) => add("GET", client.call(&[b"GET", k])),
        DataType::Json(_) => {
            // The text is compared as JSON: format 1 prints it again.
            let reply = client.call(&[b"JSON.GET", k, b"$"]);
            let parsed: serde_json::Value = serde_json::from_slice(&bulk(&reply)).unwrap();
            add("JSON.GET", Reply::Simple(parsed.to_string()));
        }
        DataType::List(items) => {
            add("LLEN", client.call(&[b"LLEN", k]));
            add("LRANGE 0 -1", client.call(&[b"LRANGE", k, b"0", b"-1"]));
            add("LRANGE 1 3", client.call(&[b"LRANGE", k, b"1", b"3"]));
            add("LRANGE -2 -1", client.call(&[b"LRANGE", k, b"-2", b"-1"]));
            let _ = items;
        }
        DataType::Set(members) => {
            add("SCARD", client.call(&[b"SCARD", k]));
            add("SMEMBERS", sorted(client.call(&[b"SMEMBERS", k]), 1));
            for member in members.iter().take(3) {
                add("SISMEMBER", client.call(&[b"SISMEMBER", k, member.as_bytes()]));
            }
            add("SISMEMBER absent", client.call(&[b"SISMEMBER", k, b"no such member"]));
        }
        DataType::Hash(pairs) => {
            add("HGETALL", sorted(client.call(&[b"HGETALL", k]), 2));
            for field in pairs.keys().take(3) {
                add("HGET", client.call(&[b"HGET", k, field.as_bytes()]));
            }
            add("HEXISTS absent", client.call(&[b"HEXISTS", k, b"no such field"]));
        }
        DataType::SortedSet(members) => {
            add("ZCARD", client.call(&[b"ZCARD", k]));
            add("ZRANGE 0 -1 WITHSCORES", client.call(&[b"ZRANGE", k, b"0", b"-1", b"WITHSCORES"]));
            add("ZRANGE 1 2", client.call(&[b"ZRANGE", k, b"1", b"2"]));
            add("ZRANGE -3 -1", client.call(&[b"ZRANGE", k, b"-3", b"-1"]));
            for member in members.keys().take(3) {
                add("ZSCORE", client.call(&[b"ZSCORE", k, member.as_bytes()]));
            }
        }
        DataType::Stream(entries) => {
            add("XLEN", client.call(&[b"XLEN", k]));
            // The reply is flat: ID, fields and values, ID, ... The number
            // of fields of each entry is the same on both sides, so the
            // reply is cut up by the IDs' field counts and each entry's
            // fields are sorted.
            let cut = |reply: Reply| match reply {
                Reply::Array(items) => {
                    let mut by_id: HashMap<&str, Vec<usize>> = HashMap::new();
                    for entry in entries {
                        by_id.entry(entry.id.as_str()).or_default().push(entry.fields.len());
                    }
                    let mut out = Vec::new();
                    let mut at = 0;
                    while at < items.len() {
                        let id = bulk(&items[at]);
                        let id_text = String::from_utf8(id).unwrap();
                        // Entries that share an ID come out in stored order.
                        let counts = by_id.get_mut(id_text.as_str()).unwrap_or_else(|| panic!("unknown ID {:?}", id_text));
                        let count = counts.remove(0);
                        let mut pairs: Vec<Vec<Reply>> =
                            items[at + 1..at + 1 + 2 * count].chunks(2).map(|pair| pair.to_vec()).collect();
                        pairs.sort_by_key(|pair| pair.iter().map(bulk).collect::<Vec<_>>());
                        out.push(items[at].clone());
                        out.extend(pairs.into_iter().flatten());
                        at += 1 + 2 * count;
                    }
                    Reply::Array(out)
                }
                other => other,
            };
            add("XRANGE - +", cut(client.call(&[b"XRANGE", k, b"-", b"+"])));
            add("XRANGE 2 +", cut(client.call(&[b"XRANGE", k, b"2", b"+"])));
        }
    }
    replies
}

#[test]
fn the_server_answers_the_same_on_a_migrated_database_as_on_the_original() {
    let model = model(31, 160);
    for (entries, bytes) in [(128usize, 4096usize), (4, 64)] {
        let dir = TempDir::new().unwrap();
        let original = dir.path().join("original");
        generate(&original, &model);
        let migrated = dir.path().join("migrated");
        copy_dir(&original, &migrated);

        let mut options = quiet(2);
        options.inline_max_entries = entries;
        options.inline_max_bytes = bytes;
        let report = migrate(&migrated, &options).unwrap();
        assert_eq!(report.status, MigrationStatus::Migrated);
        // And once more there and back, so that the server also reads
        // what the format-1 writer wrote.
        let there_and_back = dir.path().join("there-and-back");
        copy_dir(&migrated, &there_and_back);
        assert_eq!(migrate(&there_and_back, &quiet(1)).unwrap().status, MigrationStatus::Migrated);

        let format1 = Server::start(&original);
        let format2 = Server::start(&migrated);
        let format1_again = Server::start(&there_and_back);
        let (mut one, mut two, mut again) = (format1.client(), format2.client(), format1_again.client());
        let mut compared = 0;
        for (key, value) in &model {
            let expected = describe(&mut one, key, value);
            assert_eq!(describe(&mut two, key, value), expected, "key {:?} on the format-2 server", key);
            assert_eq!(describe(&mut again, key, value), expected, "key {:?} on the format-1 server after the way back", key);
            compared += expected.len();
        }
        assert!(compared > 800, "{}", compared);
        // A key that is nowhere.
        for client in [&mut one, &mut two, &mut again] {
            assert_eq!(client.call(&[b"EXISTS", b"no such key"]), Reply::Integer(0));
        }
        // The migrated server takes writes: to a per-element collection
        // and to a legacy stream.
        assert_eq!(two.call(&[b"SET", b"written after", b"x"]), Reply::Simple("OK".to_string()));
        assert_eq!(two.call(&[b"GET", b"written after"]), Reply::Bulk(Some(b"x".to_vec())));
        format1.stop();
        format2.stop();
        format1_again.stop();
    }
}

#[test]
fn a_database_in_use_by_a_server_is_refused_untouched() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    generate(&path, &model(41, 30));
    let server = Server::start(&path);
    let mut client = server.client();
    assert_eq!(client.call(&[b"SET", b"while running", b"1"]), Reply::Simple("OK".to_string()));

    for target in [1u32, 2] {
        let error = migrate(&path, &quiet(target)).unwrap_err().to_string();
        assert!(error.contains("in use by another process"), "{}", error);
    }
    assert!(check_database(&path).unwrap_err().to_string().contains("in use"));
    let error = migrate(&path, &MigrateOptions { check_only: true, ..quiet(2) }).unwrap_err().to_string();
    assert!(error.contains("in use"), "{}", error);
    // The command-line tool: exit status 1, a message, nothing created.
    let output = cli(&["migrate", "--to", "2", "--path", path.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "{:?}", output);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("in use by another process") && stderr.contains("Nothing was changed"), "{}", stderr);
    assert!(output.stdout.is_empty());
    let output = cli(&["check", "--path", path.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "{:?}", output);
    assert_eq!(names(dir.path()), ["db"], "nothing was created beside the database");

    // The server never noticed.
    assert_eq!(client.call(&[b"GET", b"while running"]), Reply::Bulk(Some(b"1".to_vec())));
    assert_eq!(client.call(&[b"SET", b"still", b"writable"]), Reply::Simple("OK".to_string()));
    server.stop();

    // With the server gone it works, and the write made meanwhile is there.
    let report = migrate(&path, &quiet(2)).unwrap();
    assert_eq!(report.status, MigrationStatus::Migrated);
    let storage = open(&path, 1);
    assert_eq!(block_on(storage.get("still")).unwrap(), Some(DataType::String("writable".to_string())));
}

// ---------------------------------------------------------------------
// Refusals
// ---------------------------------------------------------------------

/// Put raw records into a closed database.
fn plant(path: &Path, records: &[(&[u8], Vec<u8>)]) {
    let db = rocksdb::DB::open_default(path).unwrap();
    for (key, value) in records {
        db.put(key, value).unwrap();
    }
    db.flush().unwrap();
}

/// A migration that must be refused: the status, the exact keys, and
/// nothing changed on disk.
fn assert_refused(path: &Path, options: &MigrateOptions, expected: &[&[u8]]) -> Vec<Refusal> {
    let before = snapshot(path);
    let siblings = names(path.parent().unwrap());
    for check_only in [true, false] {
        let report = migrate(path, &MigrateOptions { check_only, ..options.clone() }).unwrap();
        assert_eq!(report.status, MigrationStatus::Refused, "check_only {}", check_only);
        assert!(!report.status.is_success());
        assert_eq!(refused_keys(&report.refusals), expected.iter().map(|key| key.to_vec()).collect::<Vec<_>>());
        assert_eq!(snapshot(path), before, "the source is untouched");
        assert_eq!(names(path.parent().unwrap()), siblings, "nothing was created");
    }
    migrate(path, options).unwrap().refusals
}

fn far_future() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64 + 3_600_000
}

#[test]
fn a_downgrade_refuses_exactly_the_keys_format_1_cannot_hold() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    // Ordinary keys around the ones in the way.
    let storage = open(&path, 2);
    block_on(async {
        storage.set("a-fine", DataType::String("v".to_string())).await.unwrap();
        storage.set("m-fine", DataType::List(vec!["1".to_string(), "2".to_string()])).await.unwrap();
        storage.set("z-fine", DataType::Set(["x".to_string()].into_iter().collect())).await.unwrap();
        storage.set("big-list", DataType::List((0..40).map(|n| format!("item-{:04}", n)).collect())).await.unwrap();
    });
    close(storage);
    let fine = migrate(&path, &MigrateOptions { check_only: true, ..quiet(1) }).unwrap();
    assert_eq!(fine.status, MigrationStatus::CheckPassed);

    // Expiry: a live one is refused; a key already expired is simply not
    // carried over.
    let expiry = far_future();
    let mut live = begin_record(ValueType::String, Encoding::Raw, false, Some(expiry), 1);
    live.push(b'v');
    let mut dead = begin_record(ValueType::String, Encoding::Raw, false, Some(1), 1);
    dead.push(b'v');
    let mut live_list = begin_record(ValueType::List, Encoding::Inline, false, Some(expiry), 8);
    inline::encode_list(&mut live_list, [&b"x"[..]]);
    plant(&path, &[(b"expiry-live", live), (b"expiry-dead", dead), (b"expiry-list", live_list)]);
    let refusals = assert_refused(&path, &quiet(1), &[b"expiry-list", b"expiry-live"]);
    assert_eq!(refusals[1].reasons, vec![RefusalReason::Expiry { expiry_ms: expiry }]);
    assert_eq!(migrate(&path, &MigrateOptions { check_only: true, ..quiet(1) }).unwrap().digest.keys, 6, "the dead key is not counted");

    // Not UTF-8, in every place a value has text.
    let raw = |value_type, encoding, freeform| begin_record(value_type, encoding, freeform, None, 16);
    let mut string = raw(ValueType::String, Encoding::Raw, false);
    string.extend_from_slice(b"\xff\xfe");
    let mut list = raw(ValueType::List, Encoding::Inline, false);
    inline::encode_list(&mut list, [&b"ok"[..], &b"\xc3"[..]]);
    let mut set = raw(ValueType::Set, Encoding::Inline, false);
    inline::encode_set(&mut set, [&b"\x80"[..]]);
    let mut hash_field = raw(ValueType::Hash, Encoding::Inline, false);
    inline::encode_hash(&mut hash_field, [(&b"\xff"[..], &b"v"[..])]);
    let mut hash_value = raw(ValueType::Hash, Encoding::Inline, false);
    inline::encode_hash(&mut hash_value, [(&b"f"[..], &b"\xff"[..])]);
    let mut zset = raw(ValueType::ZSet, Encoding::Inline, false);
    inline::encode_zset(&mut zset, [(0x8000_0000_0000_0000u64, &b"\xff"[..])]);
    let mut stream_id = raw(ValueType::Stream, Encoding::Inline, true);
    stream_id.push(1);
    inline::put_stream_entry(&mut stream_id, b"\xff", Vec::<(&[u8], &[u8])>::new());
    let mut stream_field = raw(ValueType::Stream, Encoding::Inline, false);
    stream_field.push(1);
    inline::put_stream_entry(&mut stream_field, b"1-0", vec![(&b"f"[..], &b"\xff"[..]), (&b"\xfe"[..], &b"v"[..])]);
    // A per-element set with such a member, complete with its directory
    // record, so that the checker has nothing to say about it.
    let cid = 900;
    let per_element = per_element_record(ValueType::Set, None, &PerElementBody::Counted(CountedBody { cid, count: 2 }));
    let mut fine_string = raw(ValueType::String, Encoding::Raw, false);
    fine_string.push(b'v');
    plant(
        &path,
        &[
            (b"u-string", string),
            (b"u-list", list),
            (b"u-set", set),
            (b"u-hash-field", hash_field),
            (b"u-hash-value", hash_value),
            (b"u-zset", zset),
            (b"u-stream-id", stream_id),
            (b"u-stream-field", stream_field),
            (b"u-per-element", per_element),
            (&keys::directory_key(b"u-per-element"), cid.to_be_bytes().to_vec()),
            (&keys::element_key(cid, keys::PART_MAIN, b"fine"), Vec::new()),
            (&keys::element_key(cid, keys::PART_MAIN, b"\xff"), Vec::new()),
            (keys::NEXT_CID_KEY, encode_next_cid(2048).to_vec()),
            (b"u-key-\xff", fine_string),
        ],
    );
    let expected: [&[u8]; 12] = [
        b"expiry-list",
        b"expiry-live",
        b"u-hash-field",
        b"u-hash-value",
        b"u-key-\xff",
        b"u-list",
        b"u-per-element",
        b"u-set",
        b"u-stream-field",
        b"u-stream-id",
        b"u-string",
        b"u-zset",
    ];
    let refusals = assert_refused(&path, &quiet(1), &expected);
    let reasons = |key: &[u8]| refusals.iter().find(|refusal| refusal.key == key).unwrap().reasons.clone();
    assert_eq!(reasons(b"u-string"), vec![RefusalReason::NotUtf8 { what: "the value" }]);
    assert_eq!(reasons(b"u-list"), vec![RefusalReason::NotUtf8 { what: "a list item" }]);
    assert_eq!(reasons(b"u-set"), vec![RefusalReason::NotUtf8 { what: "a set member" }]);
    assert_eq!(reasons(b"u-per-element"), vec![RefusalReason::NotUtf8 { what: "a set member" }]);
    assert_eq!(reasons(b"u-hash-field"), vec![RefusalReason::NotUtf8 { what: "a hash field" }]);
    assert_eq!(reasons(b"u-hash-value"), vec![RefusalReason::NotUtf8 { what: "a hash value" }]);
    assert_eq!(reasons(b"u-zset"), vec![RefusalReason::NotUtf8 { what: "a sorted-set member" }]);
    assert_eq!(reasons(b"u-stream-id"), vec![RefusalReason::NotUtf8 { what: "a stream entry ID" }]);
    assert_eq!(
        reasons(b"u-stream-field"),
        vec![RefusalReason::NotUtf8 { what: "a stream entry value" }, RefusalReason::NotUtf8 { what: "a stream entry field" }]
    );
    assert_eq!(reasons(b"u-key-\xff"), vec![RefusalReason::NotUtf8 { what: "the key" }]);
    // One line per key: the key quoted, a tab, the reason.
    let line = refusals.iter().find(|refusal| refusal.key == b"u-key-\xff").unwrap().to_string();
    assert_eq!(line, "b\"u-key-\\xff\"\tthe key is not valid UTF-8, and storage format 1 stores text");

    // Too large: the limit is on the exact size of the format-1 value.
    let big = bincode::serialize(&DataType::List((0..40).map(|n| format!("item-{:04}", n)).collect())).unwrap().len() as u64;
    let mut small_limit = quiet(1);
    small_limit.max_v1_value_bytes = big - 1;
    let mut with_size = expected.to_vec();
    with_size.insert(0, b"big-list");
    let refusals = assert_refused(&path, &small_limit, &with_size);
    assert_eq!(refusals[0].reasons, vec![RefusalReason::TooLarge { bytes: big, limit: big - 1 }]);
    // A key can be in the way for more than one reason.
    small_limit.max_v1_value_bytes = 13;
    let refusals = migrate(&path, &small_limit).unwrap().refusals;
    let live = refusals.iter().find(|refusal| refusal.key == b"expiry-live").unwrap();
    // A one-byte string is 4 + 8 + 1 bytes: exactly the limit, so only
    // the expiry is in the way.
    assert_eq!(live.reasons, vec![RefusalReason::Expiry { expiry_ms: expiry }]);
    small_limit.max_v1_value_bytes = 12;
    let refusals = migrate(&path, &small_limit).unwrap().refusals;
    let live = refusals.iter().find(|refusal| refusal.key == b"expiry-live").unwrap();
    assert_eq!(live.reasons, vec![RefusalReason::Expiry { expiry_ms: expiry }, RefusalReason::TooLarge { bytes: 13, limit: 12 }]);

    // The command line: the list on standard output, exit status 3.
    let output = cli(&["migrate", "--to", "1", "--path", path.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(3), "{:?}", output);
    let listed: Vec<String> = String::from_utf8(output.stdout).unwrap().lines().map(|line| line.split('\t').next().unwrap().to_string()).collect();
    let shown: Vec<String> = expected.iter().map(|key| migrate::show_key(key)).collect();
    assert_eq!(listed, shown);
    assert!(String::from_utf8_lossy(&output.stderr).contains("12 key(s) cannot be carried over"));

    // With the keys in the way gone, the rest migrates.
    let db = rocksdb::DB::open_default(&path).unwrap();
    for key in expected {
        db.delete(key).unwrap();
    }
    db.delete(keys::directory_key(b"u-per-element")).unwrap();
    db.delete(keys::element_key(cid, keys::PART_MAIN, b"fine")).unwrap();
    db.delete(keys::element_key(cid, keys::PART_MAIN, b"\xff")).unwrap();
    db.flush().unwrap();
    drop(db);
    let report = migrate(&path, &quiet(1)).unwrap();
    assert_eq!(report.status, MigrationStatus::Migrated);
    assert_eq!(report.digest.keys, 4);
    let storage = open(&path, 2);
    assert_eq!(storage.format(), FormatMarker::for_new_database(1));
    assert_eq!(block_on(storage.get("expiry-dead")).unwrap(), None);
    assert_eq!(block_on(storage.get("m-fine")).unwrap(), Some(DataType::List(vec!["1".to_string(), "2".to_string()])));
}

#[test]
fn an_upgrade_refuses_exactly_the_keys_that_are_damaged_reserved_or_hold_nan() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let storage = open(&path, 1);
    block_on(async {
        storage.set("fine", DataType::String("v".to_string())).await.unwrap();
        storage.set("fine-zset", DataType::SortedSet([("a".to_string(), 1.0)].into_iter().collect())).await.unwrap();
        // Possible only through the embedded API of earlier versions.
        let with_nan: BTreeMap<String, f64> =
            [("ok".to_string(), 2.0), ("n1".to_string(), f64::NAN), ("n2".to_string(), -f64::NAN)].into_iter().collect();
        storage.set("nan-scores", DataType::SortedSet(with_nan)).await.unwrap();
    });
    close(storage);

    // A NaN is readable in format 1: the checker of format 1 accepts it,
    // and a migration to format 1 has nothing to do.
    assert!(check_database(&path).unwrap().is_clean());
    let refusals = assert_refused(&path, &quiet(2), &[b"nan-scores"]);
    assert_eq!(refusals[0].reasons, vec![RefusalReason::NanScore { members: 2, first_member: b"n1".to_vec() }]);
    let line = refusals[0].to_string();
    assert!(line.starts_with("\"nan-scores\"\t2 sorted-set member(s) have a NaN score"), "{}", line);

    let good = bincode::serialize(&DataType::List(vec!["abc".to_string(), "def".to_string()])).unwrap();
    let mut invalid_utf8 = good.clone();
    let at = invalid_utf8.len() - 1;
    invalid_utf8[at] = 0xff;
    plant(
        &path,
        &[
            (b"c-truncated", good[..good.len() - 2].to_vec()),
            (b"c-tag", hex("09000000 0000000000000000")),
            (b"c-empty", Vec::new()),
            (b"c-json", bincode::serialize(&DataType::String("{not json".to_string())).unwrap().iter().enumerate().map(|(i, b)| if i == 0 { 5 } else { *b }).collect()),
            (b"c-utf8", invalid_utf8),
            (b"c-count", hex("01000000 ffffffffffffff7f 0100000000000000 61")),
            (b"\x00reserved-by-nobody", b"x".to_vec()),
            (b"\x00diskdb\x00next_cid", encode_next_cid(5).to_vec()),
        ],
    );
    let expected: [&[u8]; 9] = [
        b"\x00diskdb\x00next_cid",
        b"\x00reserved-by-nobody",
        b"c-count",
        b"c-empty",
        b"c-json",
        b"c-tag",
        b"c-truncated",
        b"c-utf8",
        b"nan-scores",
    ];
    let refusals = assert_refused(&path, &quiet(2), &expected);
    assert_eq!(refusals[0].reasons, vec![RefusalReason::ReservedKey]);
    for refusal in &refusals[2..8] {
        assert!(matches!(refusal.reasons[..], [RefusalReason::Corrupt(_)]), "{:?}", refusal);
    }
    assert!(refusals[4].to_string().contains("the JSON text does not parse"), "{}", refusals[4]);
    assert!(refusals[5].to_string().contains("unknown type tag 9"), "{}", refusals[5]);

    // `diskdb check` on format 1 finds the same damaged keys (a NaN is
    // not damage), exits with 3, and changes nothing.
    let before = snapshot(&path);
    let outcome = check_database(&path).unwrap();
    assert_eq!(outcome.format, 1);
    assert_eq!(outcome.problems.len(), 8, "{:?}", outcome.problems);
    assert!(outcome.problems.iter().any(|problem| problem.starts_with("key \"c-tag\": the record does not decode")));
    let output = cli(&["check", "--path", path.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(3), "{:?}", output);
    assert_eq!(String::from_utf8(output.stdout).unwrap().lines().count(), 8);
    assert_eq!(snapshot(&path), before);

    // The server still serves the database it could not migrate.
    let server = Server::start(&path);
    assert_eq!(server.client().call(&[b"GET", b"fine"]), Reply::Bulk(Some(b"v".to_vec())));
}

#[test]
fn a_damaged_format2_source_is_reported_with_its_key_and_left_alone() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let storage_options =
        StorageOptions { sync_mode: SyncMode::No, new_database_format: 2, inline_max_entries: 4, inline_max_bytes: 64, ..StorageOptions::default() };
    let storage = Arc::new(RocksDBStorage::with_options(&path, &storage_options).unwrap());
    block_on(async {
        storage.set("fine", DataType::String("v".to_string())).await.unwrap();
        storage.set("hash", DataType::Hash((0..20).map(|n| (format!("f{:02}", n), "v".to_string())).collect())).await.unwrap();
        storage.set("list", DataType::List((0..20).map(|n| n.to_string()).collect())).await.unwrap();
    });
    let report = storage.check().unwrap().unwrap();
    let cid_of = |key: &[u8]| report.collections.iter().find(|c| c.key == key).unwrap().body.cid();
    let (hash_cid, list_cid) = (cid_of(b"hash"), cid_of(b"list"));
    close(storage);
    let sound = snapshot(&path);

    // One element record gone from a per-element hash: the header counts
    // an element that is not there.
    let db = rocksdb::DB::open_default(&path).unwrap();
    db.delete(keys::element_key(hash_cid, keys::PART_MAIN, b"f07")).unwrap();
    db.flush().unwrap();
    drop(db);
    let before = snapshot(&path);
    for check_only in [true, false] {
        let error = migrate(&path, &MigrateOptions { check_only, ..quiet(1) }).unwrap_err().to_string();
        assert!(error.contains("\"hash\"") && error.contains("the header counts 20 elements but 19 records exist"), "{}", error);
        assert_eq!(snapshot(&path), before);
        assert_eq!(names(dir.path()), ["db"]);
    }
    let outcome = check_database(&path).unwrap();
    assert!(!outcome.is_clean());
    assert!(outcome.problems.iter().any(|problem| problem.contains("hash")), "{:?}", outcome.problems);
    let output = cli(&["check", "--path", path.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(3), "{:?}", output);
    assert!(!output.stdout.is_empty());

    // A header that does not decode is a refusal, with the key.
    std::fs::remove_dir_all(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    for (name, bytes) in &sound {
        std::fs::write(path.join(name), bytes).unwrap();
    }
    plant(&path, &[(b"bad-kind", vec![0x93, 0x00]), (b"bad-inline", vec![0x31, 0x00, 0x05]), (b"bad-json", b"\x60\x00{".to_vec())]);
    assert_refused(&path, &quiet(1), &[b"bad-inline", b"bad-json", b"bad-kind"]);

    // Records that are structurally wrong but that no header points at
    // (an orphan element, a list item out of place) are the checker's to
    // find: the migration stops with its report.
    std::fs::remove_dir_all(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    for (name, bytes) in &sound {
        std::fs::write(path.join(name), bytes).unwrap();
    }
    plant(&path, &[(&keys::element_key(list_cid + 500, keys::PART_MAIN, b"orphan"), Vec::new())]);
    let before = snapshot(&path);
    let report = migrate(&path, &quiet(1)).unwrap();
    assert_eq!(report.status, MigrationStatus::SourceDamaged);
    assert_eq!(report.source_problems.len(), 1, "{:?}", report.source_problems);
    assert_eq!(snapshot(&path), before);
    assert_eq!(names(dir.path()), ["db"]);
    let output = cli(&["migrate", "--to", "1", "--path", path.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(3), "{:?}", output);
    assert_eq!(String::from_utf8(output.stdout).unwrap().lines().count(), 1);
}

#[test]
fn readers_survive_arbitrary_format2_records() {
    let mut rng = Rng(909);
    let mut problems = 0;
    let mut errors = 0;
    for round in 0..60 {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        close(open(&path, 2));
        let db = rocksdb::DB::open_default(&path).unwrap();
        for _ in 0..40 {
            let cid = 1 + rng.below(6);
            let kind = *rng.pick(&[0x10u8, 0x60, 0x21, 0x31, 0x41, 0x51, 0x71, 0x22, 0x32, 0x42, 0x52, 0x72, 0x00, 0x93]);
            let mut record = vec![kind, *rng.pick(&[0u8, 0, 0, 1, 2, 3, 4])];
            match kind & 0x0f {
                2 if rng.chance(3, 4) => {
                    record.truncate(2);
                    record[1] = 0;
                    record.extend_from_slice(&cid.to_be_bytes());
                    match kind {
                        0x22 => {
                            let head = *rng.pick(&[0u64, 5, 1 << 63, u64::MAX - 3]);
                            record.extend_from_slice(&head.to_be_bytes());
                            record.extend_from_slice(&head.wrapping_add(rng.below(4)).to_be_bytes());
                        }
                        0x72 => {
                            record.push(1 + rng.below(3) as u8);
                            record.extend_from_slice(&rng.below(3).to_be_bytes());
                            record.extend_from_slice(&rng.below(3).to_be_bytes());
                        }
                        _ => record.push(1 + rng.below(3) as u8),
                    }
                }
                _ => record.extend((0..rng.below(12)).map(|_| *rng.pick(&[0u8, 1, 2, 3, 0x31, 0x2d, 0x30, 0x7b, 0x7d, 0xff]))),
            }
            db.put(format!("k{}", rng.below(30)).as_bytes(), &record).unwrap();
            // Element records of any shape under the same few IDs.
            let suffix: Vec<u8> = (0..*rng.pick(&[0usize, 1, 8, 16, 17])).map(|_| rng.below(3) as u8).collect();
            let value: Vec<u8> = (0..*rng.pick(&[0usize, 1, 8, 9])).map(|_| rng.below(4) as u8).collect();
            db.put(keys::element_key(cid, rng.below(3) as u8, &suffix), &value).unwrap();
        }
        db.flush().unwrap();
        drop(db);

        // Nothing panics; a read either works or names what is wrong.
        let db = rocksdb::DB::open_for_read_only(&rocksdb::Options::default(), &path, false).unwrap();
        let mut collect = Collect::default();
        if V2Reader::new(&db, 5).export(&mut collect).is_err() {
            errors += 1;
        }
        problems += collect.problems.len();
        drop(db);
        let outcome = check_database(&path).unwrap();
        let report = migrate(&path, &MigrateOptions { check_only: true, ..quiet(1) });
        if outcome.is_clean() {
            assert_eq!(report.unwrap().status, MigrationStatus::CheckPassed, "round {}", round);
        } else {
            assert!(report.map(|report| !report.status.is_success()).unwrap_or(true), "round {}", round);
        }
        assert_eq!(names(dir.path()), ["db"]);
    }
    assert!(problems > 100 && errors > 5, "{} problems, {} errors", problems, errors);
}

#[test]
fn a_reader_that_fails_names_the_key() {
    // A format-1 reader's problem reaches a sink that has no use for it
    // as an error naming the key.
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    close(open(&path, 1));
    plant(&path, &[(b"broken key", vec![1, 2, 3])]);
    let db = rocksdb::DB::open_for_read_only(&rocksdb::Options::default(), &path, false).unwrap();
    let error = V1Reader::new(&db).export(&mut DigestlessSink).unwrap_err().to_string();
    assert!(error.contains("\"broken key\"") && error.contains("does not decode"), "{}", error);
}

struct DigestlessSink;

impl ExportSink for DigestlessSink {
    fn begin_key(&mut self, _info: &KeyInfo<'_>) -> Result<()> {
        Ok(())
    }

    fn element(&mut self, _element: &Element<'_>) -> Result<()> {
        Ok(())
    }

    fn end_key(&mut self) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------
// Failures and interruptions
// ---------------------------------------------------------------------

#[test]
fn a_digest_mismatch_aborts_and_removes_the_destination() {
    for target in [2u32, 1] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let model = model(51, 50);
        generate(&path, &model);
        if target == 1 {
            migrate(&path, &quiet(2)).unwrap();
            for backup in swap::backups_of(&path) {
                std::fs::remove_dir_all(backup).unwrap();
            }
        }
        let before = snapshot(&path);
        let options = MigrateOptions { test_hook: Some(TestHook::TamperWithDestination), ..quiet(target) };
        let error = migrate(&path, &options).unwrap_err().to_string();
        assert!(error.contains("The new copy does not hold what the source holds"), "{}", error);
        assert!(error.contains(&format!("{} keys", model.len())) && error.contains(&format!("{} keys", model.len() + 1)), "{}", error);
        assert_eq!(names(dir.path()), ["db"], "the destination was removed");
        assert_eq!(snapshot(&path), before, "the source is untouched");
        assert_holds(&path, &model, "after the aborted migration");
        // Nothing is left to resume, and the server starts.
        assert_eq!(migrate(&path, &MigrateOptions::resume()).unwrap().status, MigrationStatus::NothingToResume);
        assert_eq!(migrate(&path, &quiet(target)).unwrap().status, MigrationStatus::Migrated);
    }
}

const STEPS: [Step; 7] = [
    Step::DestinationCreated,
    Step::Stamped,
    Step::Copied,
    Step::Verified,
    Step::Finalized,
    Step::SentinelRemoved,
    Step::SourceRenamed,
];

/// A database in the format before `target`, stopped at `step` of a
/// migration to `target`.
fn interrupted(dir: &Path, model: &BTreeMap<String, DataType>, target: u32, step: Step) -> PathBuf {
    let path = dir.join("db");
    generate(&path, model);
    if target == 1 {
        migrate(&path, &quiet(2)).unwrap();
        for backup in swap::backups_of(&path) {
            std::fs::remove_dir_all(backup).unwrap();
        }
    }
    let options = MigrateOptions { test_hook: Some(TestHook::StopAfter(step)), ..quiet(target) };
    let error = migrate(&path, &options).unwrap_err().to_string();
    assert!(error.contains(&format!("{:?}", step)), "{}", error);
    assert!(migrating(&path).exists(), "{:?}", step);
    path
}

#[test]
fn an_interruption_at_any_step_leaves_a_state_that_is_refused_by_the_server_and_resolved_by_resume() {
    let model = model(61, 40);
    let expected = model_digest(&model);
    for target in [2u32, 1] {
        let source_format = 3 - target;
        for step in STEPS {
            let context = format!("to format {}, stopped after {:?}", target, step);
            let dir = TempDir::new().unwrap();
            let path = interrupted(dir.path(), &model, target, step);

            // What is on disk.
            let leftover = swap::inspect(&migrating(&path));
            match step {
                Step::SentinelRemoved | Step::SourceRenamed => {
                    assert_eq!(leftover, Leftover::Complete(FormatMarker::for_new_database(target)), "{}", context)
                }
                _ => assert_eq!(leftover, Leftover::Incomplete, "{}", context),
            }
            assert_eq!(path.exists(), step != Step::SourceRenamed, "{}", context);
            if step != Step::SourceRenamed {
                // The source was only read.
                assert_eq!(marker_of(&path), Some(FormatMarker::for_new_database(source_format)), "{}", context);
            }

            // The server refuses to start, and says what to do. So does
            // opening the database from a program. Neither creates a
            // database where the old one was moved away.
            let stderr = server_refuses(&path);
            assert!(stderr.contains("diskdb migrate --resume") && stderr.contains(".migrating exists"), "{}: {}", context, stderr);
            let refused = RocksDBStorage::new(&path).err().unwrap().to_string();
            assert!(refused.contains("diskdb migrate --resume"), "{}: {}", context, refused);
            assert_eq!(path.exists(), step != Step::SourceRenamed, "{}: the server created nothing", context);

            // Running the migration again, without --resume.
            let again = migrate(&path, &quiet(target));
            match step {
                Step::SentinelRemoved | Step::SourceRenamed => {
                    let error = again.unwrap_err().to_string();
                    assert!(error.contains("diskdb migrate --resume") && error.contains("Nothing was changed"), "{}: {}", context, error);
                }
                _ => {
                    // The worthless leftover is replaced by a new run.
                    let report = again.unwrap();
                    assert_eq!(report.status, MigrationStatus::Migrated, "{}", context);
                    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
                    assert_eq!(report.digest, expected);
                    assert_holds(&path, &model, &context);
                    assert_eq!(marker_of(&path), Some(FormatMarker::for_new_database(target)));
                    continue;
                }
            }

            // --resume, through the command line.
            let output = cli(&["migrate", "--resume", "--path", path.to_str().unwrap()]);
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert_eq!(output.status.code(), Some(0), "{}: {}", context, stderr);
            assert!(stderr.contains("Resumed and finished"), "{}: {}", context, stderr);
            assert!(!migrating(&path).exists(), "{}", context);
            assert_eq!(marker_of(&path), Some(FormatMarker::for_new_database(target)), "{}", context);
            assert_eq!(digest_of(&path), expected, "{}", context);
            assert_holds(&path, &model, &context);
            // The old database is beside it, whole.
            let backups = swap::backups_of(&path);
            assert_eq!(backups.len(), 1, "{}", context);
            assert_eq!(marker_of(&backups[0]), Some(FormatMarker::for_new_database(source_format)), "{}", context);
            assert_eq!(digest_of(&backups[0]), expected, "{}", context);
            // And the server starts.
            let server = Server::start(&path);
            assert_eq!(server.client().call(&[b"EXISTS", b"no such key"]), Reply::Integer(0));
            server.stop();
            // A second --resume finds nothing.
            assert_eq!(migrate(&path, &MigrateOptions::resume()).unwrap().status, MigrationStatus::NothingToResume);
        }
    }
}

#[test]
fn resume_cleans_up_an_unfinished_copy_and_leaves_the_database_as_it_was() {
    let model = model(62, 30);
    for step in [Step::DestinationCreated, Step::Stamped, Step::Copied, Step::Verified, Step::Finalized] {
        let dir = TempDir::new().unwrap();
        let path = interrupted(dir.path(), &model, 2, step);
        let before = snapshot(&path);
        let report = migrate(&path, &MigrateOptions::resume()).unwrap();
        assert_eq!(report.status, MigrationStatus::CleanedUp, "{:?}", step);
        assert!(report.to_string().contains("is unchanged; run the migration again"), "{}", report);
        assert_eq!(names(dir.path()), ["db"], "{:?}", step);
        assert_eq!(snapshot(&path), before, "{:?}", step);
        // The server starts on the unchanged database.
        let server = Server::start(&path);
        assert_eq!(server.client().call(&[b"EXISTS", b"no such key"]), Reply::Integer(0));
        server.stop();
        assert_eq!(migrate(&path, &quiet(2)).unwrap().status, MigrationStatus::Migrated);
        assert_holds(&path, &model, "after cleaning up and migrating");
    }
}

#[test]
fn states_no_migration_leaves_are_reported_and_never_touched() {
    let model = model(63, 20);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    generate(&path, &model);
    let leftover = migrating(&path);
    let before = snapshot(&path);

    // Something else is at the destination path: a file, then a directory
    // with files that are nobody's.
    std::fs::write(&leftover, b"not a directory").unwrap();
    for options in [quiet(2), MigrateOptions::resume()] {
        let error = migrate(&path, &options).unwrap_err().to_string();
        assert!(error.contains("not something a migration left") && error.contains("not a directory"), "{}", error);
    }
    assert!(server_refuses(&path).contains("db.migrating exists"));
    assert_eq!(std::fs::read(&leftover).unwrap(), b"not a directory");
    std::fs::remove_file(&leftover).unwrap();

    std::fs::create_dir(&leftover).unwrap();
    std::fs::write(leftover.join("notes.txt"), b"mine").unwrap();
    for options in [quiet(2), MigrateOptions::resume()] {
        let error = migrate(&path, &options).unwrap_err().to_string();
        assert!(error.contains("not something a migration left"), "{}", error);
    }
    assert_eq!(names(&leftover), ["notes.txt"]);
    assert_eq!(snapshot(&path), before);
    // `--check-only` only reads, so it does not mind.
    assert_eq!(migrate(&path, &MigrateOptions { check_only: true, ..quiet(2) }).unwrap().status, MigrationStatus::CheckPassed);
    std::fs::remove_dir_all(&leftover).unwrap();

    // An empty directory is what a crash right after creating it leaves.
    std::fs::create_dir(&leftover).unwrap();
    assert_eq!(swap::inspect(&leftover), Leftover::Incomplete);
    assert!(server_refuses(&path).contains("diskdb migrate --resume"));
    assert_eq!(migrate(&path, &MigrateOptions::resume()).unwrap().status, MigrationStatus::CleanedUp);
    assert_eq!(names(dir.path()), ["db"]);

    // A complete copy that is not a migration of this database (here: of
    // another one) is not swapped in.
    let other = dir.path().join("other");
    generate(&other, &crate::model(64, 5));
    migrate(&other, &quiet(2)).unwrap();
    std::fs::rename(&other, &leftover).unwrap();
    for backup in swap::backups_of(&other) {
        std::fs::remove_dir_all(backup).unwrap();
    }
    let error = migrate(&path, &MigrateOptions::resume()).unwrap_err().to_string();
    assert!(error.contains("is not a migration of the database") && error.contains("Nothing was touched"), "{}", error);
    assert_eq!(snapshot(&path), before);
    assert_eq!(names(dir.path()), ["db", "db.migrating"]);
    std::fs::remove_dir_all(&leftover).unwrap();

    // An unfinished copy with no database beside it.
    let lone = dir.path().join("lone");
    std::fs::create_dir(migrating(&lone)).unwrap();
    std::fs::write(migrating(&lone).join(swap::SENTINEL), b"").unwrap();
    let error = migrate(&lone, &MigrateOptions::resume()).unwrap_err().to_string();
    assert!(error.contains("No migration leaves this state"), "{}", error);
    assert!(server_refuses(&lone).contains("the database directory itself is missing"));
    assert!(!lone.exists(), "the server did not create a database");

    // No database at all.
    let error = migrate(&dir.path().join("nothing-here"), &quiet(2)).unwrap_err().to_string();
    assert!(error.contains("No database at"), "{}", error);
    let empty = dir.path().join("empty-dir");
    std::fs::create_dir(&empty).unwrap();
    let error = migrate(&empty, &quiet(2)).unwrap_err().to_string();
    assert!(error.contains("not a DiskDB database"), "{}", error);
    assert!(names(&empty).is_empty(), "nothing was created in it");

    // A name already taken for the backup is not reused.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    for second in now..now + 4 {
        std::fs::create_dir(dir.path().join(format!("db.pre-migration-v1-{}", second))).unwrap();
    }
    let report = migrate(&path, &quiet(2)).unwrap();
    let backup = report.backup.unwrap();
    assert!(!names(&backup).is_empty());
    assert_eq!(snapshot(&backup), before);
    for second in now..now + 4 {
        assert!(names(&dir.path().join(format!("db.pre-migration-v1-{}", second))).is_empty(), "an existing directory was left alone");
    }
}

#[cfg(unix)]
#[test]
fn a_read_only_source_directory_is_read_and_never_written() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let model = model(71, 30);
    generate(&path, &model);
    let before = snapshot(&path);
    let set_mode = |directory: &Path, dir_mode: u32, file_mode: u32| {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(file_mode)).unwrap();
        }
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(dir_mode)).unwrap();
    };
    set_mode(&path, 0o555, 0o444);
    if std::fs::write(path.join("probe"), b"").is_ok() {
        // Running as a user that permissions do not bind (root).
        let _ = std::fs::remove_file(path.join("probe"));
        set_mode(&path, 0o755, 0o644);
        return;
    }

    let checked = migrate(&path, &MigrateOptions { check_only: true, ..quiet(2) }).unwrap();
    assert_eq!(checked.status, MigrationStatus::CheckPassed);
    assert!(check_database(&path).unwrap().is_clean());
    assert_eq!(snapshot(&path), before);

    // The migration itself needs to write only beside the database.
    let report = migrate(&path, &quiet(2)).unwrap();
    assert_eq!(report.status, MigrationStatus::Migrated);
    let backup = report.backup.unwrap();
    assert_eq!(snapshot(&backup), before, "the read-only source is byte for byte what it was");
    assert_holds(&path, &model, "migrated from a read-only directory");

    // A parent directory that cannot be written to: refused before
    // anything happens.
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    let inner = locked.join("db");
    generate(&inner, &model);
    let inner_before = snapshot(&inner);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let error = migrate(&inner, &quiet(2)).unwrap_err().to_string();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(error.contains("Cannot create") && error.contains("Nothing was changed"), "{}", error);
    assert_eq!(snapshot(&inner), inner_before);
    assert_eq!(names(&locked), ["db"]);

    // So that the temporary directory can be removed.
    set_mode(&backup, 0o755, 0o644);
}

// ---------------------------------------------------------------------
// The command line
// ---------------------------------------------------------------------

fn cli(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_diskdb"))
        .args(arguments)
        .env_remove("DISKDB_PATH")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn the_command_line_migrates_checks_and_explains_itself() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let model = model(81, 60);
    generate(&path, &model);
    let expected = model_digest(&model);
    let digest_text = format!("{:016x}{:016x}", expected.sum, expected.xor);
    let path_text = path.to_str().unwrap();

    // check, on format 1.
    let output = cli(&["check", "--path", path_text]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "{}", stderr);
    assert!(output.stdout.is_empty());
    assert!(stderr.contains("storage format 1") && stderr.contains("No problems found") && stderr.contains(&digest_text), "{}", stderr);

    // --check-only writes nothing.
    let before = snapshot(&path);
    let output = cli(&["migrate", "--to", "2", "--check-only", "--path", path_text]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "{}", stderr);
    assert!(stderr.contains("can be migrated to storage format 2. Nothing was changed.") && stderr.contains(&digest_text), "{}", stderr);
    assert_eq!(snapshot(&path), before);
    assert_eq!(names(dir.path()), ["db"]);

    // migrate, with the path from the environment.
    let output = Command::new(env!("CARGO_BIN_EXE_diskdb"))
        .args(["migrate", "--to", "2", "--quiet"])
        .env("DISKDB_PATH", &path)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "{}", stderr);
    assert!(output.stdout.is_empty());
    assert!(stderr.contains("from storage format 1 to storage format 2"), "{}", stderr);
    assert!(stderr.contains(&format!("Keys: {}", model.len())) && stderr.contains(&digest_text), "{}", stderr);
    assert!(stderr.contains("db.pre-migration-v1-") && stderr.contains("Nothing deletes it"), "{}", stderr);
    assert_holds(&path, &model, "migrated by the command line");

    // check, on format 2, and the same digest.
    let output = cli(&["check", "--path", path_text]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "{}", stderr);
    assert!(stderr.contains("storage format 2") && stderr.contains(&digest_text), "{}", stderr);

    // Already there.
    let output = cli(&["migrate", "--to", "2", "--path", path_text]);
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stderr).contains("already in storage format 2"));
    // Nothing to resume.
    let output = cli(&["migrate", "--resume", "--path", path_text]);
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stderr).contains("No unfinished migration"));

    // And back, with a size limit that everything fits.
    let output = cli(&["migrate", "--to", "1", "--max-v1-value-bytes", "100000000", "--no-space-check", "--path", path_text]);
    assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(marker_of(&path), Some(FormatMarker::for_new_database(1)));
    assert_eq!(digest_of(&path), expected);

    // Bad command lines: exit status 2, the usage, nothing done.
    for arguments in [
        &["migrate"][..],
        &["migrate", "--to"],
        &["migrate", "--to", "3"],
        &["migrate", "--to", "two"],
        &["migrate", "--to", "2", "--path"],
        &["migrate", "--to", "2", "--frobnicate"],
        &["migrate", "--to", "2", "--max-v1-value-bytes", "lots"],
        &["migrate", "--resume", "--check-only"],
        &["check", "--to", "2"],
        &["check", "extra"],
        &["serve"],
        &["--version"],
    ] {
        let output = cli(arguments);
        assert_eq!(output.status.code(), Some(2), "{:?}: {:?}", arguments, output);
        assert!(String::from_utf8_lossy(&output.stderr).contains("Usage:"), "{:?}", arguments);
        assert!(output.stdout.is_empty());
    }
    let output = cli(&["--help"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("diskdb migrate --to <1|2>"));
    // A path that is not a database: exit status 1.
    let output = cli(&["migrate", "--to", "2", "--path", dir.path().join("absent").to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("No database at"));
    assert!(!dir.path().join("absent").exists());
}

// ---------------------------------------------------------------------
// Large data, run by hand
// ---------------------------------------------------------------------

/// Run the binary under `/usr/bin/time` and return its exit status, its
/// wall-clock seconds and its peak resident memory in bytes, if the
/// platform's `time` reports one.
fn timed(arguments: &[&str]) -> (Option<i32>, f64, Option<u64>, String) {
    let flag = if cfg!(target_os = "macos") { "-l" } else { "-v" };
    let started = Instant::now();
    let output = Command::new("/usr/bin/time")
        .arg(flag)
        .arg(env!("CARGO_BIN_EXE_diskdb"))
        .args(arguments)
        .env_remove("DISKDB_PATH")
        .stdin(Stdio::null())
        .output()
        .expect("/usr/bin/time is needed to measure memory");
    let seconds = started.elapsed().as_secs_f64();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let peak = stderr.lines().find_map(|line| {
        let line = line.trim();
        if cfg!(target_os = "macos") {
            // "  123456789  maximum resident set size", in bytes.
            line.strip_suffix("maximum resident set size").and_then(|n| n.trim().parse::<u64>().ok())
        } else {
            // "Maximum resident set size (kbytes): 12345".
            line.strip_prefix("Maximum resident set size (kbytes):").and_then(|n| n.trim().parse::<u64>().ok()).map(|kb| kb * 1024)
        }
    });
    (output.status.code(), seconds, peak, stderr)
}

fn megabytes(bytes: Option<u64>) -> String {
    match bytes {
        Some(bytes) => format!("{:.0} MiB", bytes as f64 / (1024.0 * 1024.0)),
        None => "not measured".to_string(),
    }
}

/// A format-2 database holding one hash of `fields` fields with values of
/// `value_len` bytes, built with `HSET` so that nothing of the migration
/// code is involved.
fn one_big_hash(path: &Path, fields: usize, value_len: usize) {
    let storage = open(path, 2);
    let executor = diskdb::commands::CommandExecutor::new(storage.clone());
    block_on(async {
        for n in 0..fields {
            let value = format!("{:0width$}", n, width = value_len);
            executor
                .execute(diskdb::protocol::Request::HSet { key: "big".to_string(), field: format!("field-{:09}", n), value })
                .await
                .unwrap();
        }
    });
    drop(executor);
    close(storage);
}

/// Run by hand, in a release build:
/// `cargo test --offline --release --test migration_test two_million -- --ignored --nocapture`
#[test]
#[ignore = "builds a 2,000,000-field hash; run by hand in a release build"]
fn two_million_elements_pass_through_the_reader_the_digest_and_the_checker_in_bounded_memory() {
    const FIELDS: usize = 2_000_000;
    const VALUE_LEN: usize = 120;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let started = Instant::now();
    one_big_hash(&path, FIELDS, VALUE_LEN);
    let logical = FIELDS as u64 * (15 + VALUE_LEN as u64);
    println!("built a per-element hash of {} fields, {} MiB of fields and values, in {:.0} s", FIELDS, logical >> 20, started.elapsed().as_secs_f64());
    let path_text = path.to_str().unwrap();
    // Well under the size of the collection, which is what "bounded"
    // has to mean here.
    let limit = 160 * 1024 * 1024;

    // The checker and the format-2 reader with the digest.
    let (status, seconds, peak, stderr) = timed(&["check", "--path", path_text]);
    println!("diskdb check: {:.1} s, peak resident memory {}", seconds, megabytes(peak));
    assert_eq!(status, Some(0), "{}", stderr);
    assert!(stderr.contains(&format!("Elements: {}", FIELDS)), "{}", stderr);
    assert!(peak.is_none_or(|peak| peak < limit), "{}", megabytes(peak));

    // migrate --check-only to format 1: reader, digest, refusal check and
    // the consistency check of the source. As one format-1 value the hash
    // would be larger than the default limit, and that is found without
    // building it.
    let v1_bytes = 12 + FIELDS as u64 * (16 + 15 + VALUE_LEN as u64);
    assert!(v1_bytes > migrate::DEFAULT_MAX_V1_VALUE_BYTES);
    let (status, seconds, peak, stderr) = timed(&["migrate", "--to", "1", "--check-only", "--quiet", "--path", path_text]);
    println!("diskdb migrate --to 1 --check-only (refused, too large): {:.1} s, peak resident memory {}", seconds, megabytes(peak));
    assert_eq!(status, Some(3), "{}", stderr);
    assert!(peak.is_none_or(|peak| peak < limit), "{}", megabytes(peak));
    let report = migrate(&path, &MigrateOptions { check_only: true, ..quiet(1) }).unwrap();
    assert_eq!(report.refusals.len(), 1);
    assert_eq!(report.refusals[0].reasons, vec![RefusalReason::TooLarge { bytes: v1_bytes, limit: migrate::DEFAULT_MAX_V1_VALUE_BYTES }]);

    // With the limit raised the check passes, still without building it.
    let (status, seconds, peak, stderr) =
        timed(&["migrate", "--to", "1", "--check-only", "--quiet", "--max-v1-value-bytes", "1000000000", "--path", path_text]);
    println!("diskdb migrate --to 1 --check-only (limit raised, passes): {:.1} s, peak resident memory {}", seconds, megabytes(peak));
    assert_eq!(status, Some(0), "{}", stderr);
    assert!(peak.is_none_or(|peak| peak < limit), "{}", megabytes(peak));
    assert_eq!(names(dir.path()), ["db"]);
}

fn small_strings(path: &Path, count: usize) {
    let storage = open(path, 1);
    block_on(async {
        for n in 0..count {
            storage.set(&format!("key:{:09}", n), DataType::String(format!("value-{:09}", n))).await.unwrap();
        }
    });
    close(storage);
}

fn collections(path: &Path, per_type: usize, elements: usize) {
    let storage = open(path, 1);
    block_on(async {
        for c in 0..per_type {
            let name = |n: usize| format!("member-{:08}", n);
            storage.set(&format!("list:{:04}", c), DataType::List((0..elements).map(name).collect())).await.unwrap();
            storage.set(&format!("set:{:04}", c), DataType::Set((0..elements).map(name).collect())).await.unwrap();
            storage
                .set(&format!("hash:{:04}", c), DataType::Hash((0..elements).map(|n| (name(n), format!("value-{:08}", n))).collect()))
                .await
                .unwrap();
            storage
                .set(&format!("zset:{:04}", c), DataType::SortedSet((0..elements).map(|n| (name(n), (n * 7 % elements) as f64)).collect()))
                .await
                .unwrap();
            let entries = (0..elements)
                .map(|n| StreamEntry {
                    id: format!("{}-0", n + 1),
                    timestamp: UNIX_EPOCH,
                    fields: [("field".to_string(), format!("value-{:08}", n))].into_iter().collect(),
                })
                .collect();
            storage.set(&format!("stream:{:04}", c), DataType::Stream(entries)).await.unwrap();
        }
    });
    close(storage);
}

/// Run by hand, in a release build:
/// `cargo test --offline --release --test migration_test measure_migrations -- --ignored --nocapture`
#[test]
#[ignore = "measurements; run by hand in a release build"]
fn measure_migrations() {
    let dir = TempDir::new().unwrap();
    let run = |name: &str, path: &Path, target: &str| {
        let size_before = swap::dir_size(path);
        let (status, seconds, peak, stderr) = timed(&["migrate", "--to", target, "--quiet", "--max-v1-value-bytes", "4000000000", "--path", path.to_str().unwrap()]);
        assert_eq!(status, Some(0), "{}", stderr);
        println!(
            "{:<44} to format {}: {:>6.1} s, peak resident memory {:>8}, database {} -> {} MiB",
            name,
            target,
            seconds,
            megabytes(peak),
            size_before >> 20,
            swap::dir_size(path) >> 20
        );
    };

    // `DISKDB_MEASURE_SCALE=3` makes the first two databases three times
    // as large, to see whether memory follows the size of the database.
    let scale: usize = std::env::var("DISKDB_MEASURE_SCALE").ok().and_then(|scale| scale.parse().ok()).unwrap_or(1);
    let strings = dir.path().join("strings");
    small_strings(&strings, 1_000_000 * scale);
    let name = format!("{} small strings", 1_000_000 * scale);
    run(&name, &strings, "2");
    run(&name, &strings, "1");

    let mixed = dir.path().join("collections");
    collections(&mixed, 100 * scale, 10_000);
    let name = format!("{} collections of 10,000, each of 5 types", 100 * scale);
    run(&name, &mixed, "2");
    run(&name, &mixed, "1");

    let hash = dir.path().join("hash");
    let storage = open(&hash, 1);
    let fields: HashMap<String, String> = (0..2_000_000).map(|n| (format!("field-{:09}", n), format!("value-{:09}", n))).collect();
    block_on(storage.set("big", DataType::Hash(fields))).unwrap();
    close(storage);
    run("one hash of 2,000,000 fields", &hash, "2");
    run("one hash of 2,000,000 fields", &hash, "1");
}

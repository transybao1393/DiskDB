//! Storage format 2: the bytes it writes, the bytes it refuses, and the
//! behaviour of a format-2 database.
//!
//! The byte tables here are the format's definition in executable form.
//! Changing one of them is a format break.

use diskdb::clock::ManualClock;
use diskdb::commands::CommandExecutor;
use diskdb::config::SyncMode;
use diskdb::data_types::{DataType, StreamEntry, StreamId};
use diskdb::protocol::{Request, Response};
use diskdb::storage::format::{FormatMarker, FORMAT_MARKER_KEY};
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::v2::codec::{
    decode_score, encode_score, put_bstr, put_u64be, put_varint, strict_stream_id, DecodeError, Reader,
};
use diskdb::storage::v2::cid::{decode_next_cid, encode_next_cid};
use diskdb::storage::v2::header::{begin_record, kind, Encoding, Header, PerElementBody, ValueType};
use diskdb::storage::v2::inline;
use diskdb::storage::v2::keys::{self, KeyClass};
use diskdb::storage::Storage;
use diskdb::{Database, DiskDBError};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};
use tempfile::TempDir;

mod common;

const DEADLINE: Duration = Duration::from_secs(60);
const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Bytes from hex text; spaces are ignored.
fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    assert!(digits.len().is_multiple_of(2), "odd number of hex digits in {:?}", text);
    digits
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn marker(format_version: u32, min_reader_version: u32) -> FormatMarker {
    FormatMarker { format_version, min_reader_version }
}

fn format2_options() -> StorageOptions {
    StorageOptions {
        new_database_format: 2,
        block_cache_bytes: 8 * 1024 * 1024,
        background_threads: 2,
        sync_mode: SyncMode::No,
        ..StorageOptions::default()
    }
}

/// Open the database directly, the way a tool with no knowledge of DiskDB would.
fn raw_open(path: &Path) -> rocksdb::DB {
    let mut opts = rocksdb::Options::default();
    opts.create_if_missing(true);
    rocksdb::DB::open(&opts, path).unwrap()
}

fn raw_dump(path: &Path) -> Vec<(Vec<u8>, Vec<u8>)> {
    raw_open(path)
        .iterator(rocksdb::IteratorMode::Start)
        .map(|entry| {
            let (key, value) = entry.unwrap();
            (key.to_vec(), value.to_vec())
        })
        .collect()
}

/// A format-2 database in a temporary directory, with a clock the test sets.
struct TestDb {
    // Declared first so the database closes before its directory goes.
    open: Option<(Arc<RocksDBStorage>, CommandExecutor)>,
    clock: Arc<ManualClock>,
    path: PathBuf,
    _dir: TempDir,
}

impl TestDb {
    fn new() -> TestDb {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let mut db = TestDb { open: None, clock: Arc::new(ManualClock::new(0)), path, _dir: dir };
        db.reopen();
        db
    }

    fn close(&mut self) {
        self.open = None;
    }

    fn reopen(&mut self) {
        self.close();
        let storage = Arc::new(RocksDBStorage::with_options(&self.path, &format2_options()).unwrap());
        // Format version 3 once a key has had an expiry time; the layout,
        // and so the minimum reader, is the same.
        assert_eq!(storage.format().min_reader_version, 2);
        assert!(storage.format().format_version <= 3);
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

    /// The bytes stored at `key`, read with the database closed.
    fn raw(&mut self, key: &str) -> Option<Vec<u8>> {
        self.close();
        let value = raw_open(&self.path).get(key.as_bytes()).unwrap();
        self.reopen();
        value
    }

    /// Store `record` at `key` behind DiskDB's back.
    fn plant(&mut self, key: &str, record: &[u8]) {
        self.close();
        raw_open(&self.path).put(key.as_bytes(), record).unwrap();
        self.reopen();
    }
}

fn text(value: &str) -> Response {
    Response::String(Some(value.to_string()))
}

fn texts(values: &[&str]) -> Response {
    Response::Array(values.iter().map(|value| text(value)).collect())
}

fn key(name: &str) -> String {
    name.to_string()
}

fn error_text(reply: &Response) -> &str {
    match reply {
        Response::Error(message) => message,
        other => panic!("expected an error, got {:?}", other),
    }
}

// ---------------------------------------------------------------------------
// Primitive encodings (specification section 6)
// ---------------------------------------------------------------------------

fn varint(value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    put_varint(&mut out, value);
    out
}

#[test]
fn varint_golden_values() {
    let table: [(u64, &str); 9] = [
        (0, "00"),
        (1, "01"),
        (127, "7f"),
        (128, "80 01"),
        (300, "ac 02"),
        (4096, "80 20"),
        (16384, "80 80 01"),
        (1 << 32, "80 80 80 80 10"),
        (u64::MAX, "ff ff ff ff ff ff ff ff ff 01"),
    ];
    for (value, bytes) in table {
        assert_eq!(varint(value), hex(bytes), "encoding {}", value);
        let encoded = hex(bytes);
        let mut reader = Reader::new(&encoded);
        assert_eq!(reader.varint(), Ok(value), "decoding {}", bytes);
        assert!(reader.is_empty());
    }
}

#[test]
fn varint_round_trips_and_stops_at_its_last_byte() {
    let mut values = vec![0, 1, 2, 126, 127, 128, 129, 255, 256, 16383, 16384, u64::from(u32::MAX), u64::MAX - 1, u64::MAX];
    values.extend((0..64).map(|shift| 1u64 << shift));
    values.extend((1..64).map(|shift| (1u64 << shift) - 1));
    for value in values {
        let mut bytes = varint(value);
        bytes.extend_from_slice(&[0xAA, 0xBB]);
        let mut reader = Reader::new(&bytes);
        assert_eq!(reader.varint(), Ok(value));
        assert_eq!(reader.remaining(), 2, "a varint must not read past its last byte ({})", value);
    }
}

#[test]
fn varint_rejections() {
    let cases: [(&str, &str); 9] = [
        ("", "no input"),
        ("80", "runs out after a continuation byte"),
        ("ff ff", "runs out after two continuation bytes"),
        ("80 00", "128 is not what 80 00 says: a final 00 is a longer form of 0"),
        ("81 00", "a longer form of 1"),
        ("ff 80 00", "a final 00 after two bytes"),
        ("ff ff ff ff ff ff ff ff ff 02", "a tenth byte above 01 overflows 64 bits"),
        ("ff ff ff ff ff ff ff ff ff 7f", "a tenth byte above 01 overflows 64 bits"),
        ("80 80 80 80 80 80 80 80 80 80 01", "eleven bytes"),
    ];
    for (bytes, why) in cases {
        let encoded = hex(bytes);
        let mut reader = Reader::new(&encoded);
        assert!(reader.varint().is_err(), "{:?} must be refused: {}", bytes, why);
        assert_eq!(reader.position(), 0, "a failed read must not move the reader ({:?})", bytes);
    }
    // The single byte 00 is the one legal encoding that ends in 00.
    assert_eq!(Reader::new(&[0x00]).varint(), Ok(0));
}

#[test]
fn byte_string_golden_values_and_rejections() {
    let mut out = Vec::new();
    put_bstr(&mut out, b"");
    put_bstr(&mut out, b"a");
    put_bstr(&mut out, b"John");
    put_bstr(&mut out, &[0u8; 300]);
    let mut expected = hex("00  01 61  04 4a 6f 68 6e  ac 02");
    expected.extend_from_slice(&[0u8; 300]);
    assert_eq!(out, expected);

    let mut reader = Reader::new(&out);
    assert_eq!(reader.bstr(), Ok(&b""[..]));
    assert_eq!(reader.bstr(), Ok(&b"a"[..]));
    assert_eq!(reader.bstr(), Ok(&b"John"[..]));
    assert_eq!(reader.bstr().map(|bytes| bytes.len()), Ok(300));
    assert!(reader.finish().is_ok());

    for bad in ["01", "03 61 62", "ac 02 00", "ff ff ff ff ff ff ff ff ff 01 61", "80"] {
        let encoded = hex(bad);
        assert!(Reader::new(&encoded).bstr().is_err(), "{:?} must be refused", bad);
    }
}

#[test]
fn fixed_width_integers_are_big_endian() {
    let mut out = Vec::new();
    put_u64be(&mut out, 0x0102_0304_0506_0708);
    put_u64be(&mut out, 1_800_000_000_000);
    assert_eq!(out, hex("01 02 03 04 05 06 07 08  00 00 01 a3 18 5c 50 00"));
    let mut reader = Reader::new(&out);
    assert_eq!(reader.u64be(), Ok(0x0102_0304_0506_0708));
    assert_eq!(reader.u64be(), Ok(1_800_000_000_000));
    assert!(reader.u64be().is_err());
    assert!(Reader::new(&[0; 7]).u64be().is_err());
}

#[test]
fn score_golden_values() {
    let table: [(f64, u64, u64); 11] = [
        (f64::NEG_INFINITY, 0xfff0000000000000, 0x000fffffffffffff),
        (-2.5, 0xc004000000000000, 0x3ffbffffffffffff),
        (-1.0, 0xbff0000000000000, 0x400fffffffffffff),
        (-0.0, 0x8000000000000000, 0x7fffffffffffffff),
        (0.0, 0x0000000000000000, 0x8000000000000000),
        (1.0, 0x3ff0000000000000, 0xbff0000000000000),
        (1.5, 0x3ff8000000000000, 0xbff8000000000000),
        (2.5, 0x4004000000000000, 0xc004000000000000),
        (100.0, 0x4059000000000000, 0xc059000000000000),
        (200.0, 0x4069000000000000, 0xc069000000000000),
        (f64::INFINITY, 0x7ff0000000000000, 0xfff0000000000000),
    ];
    for (score, bits, score8) in table {
        assert_eq!(score.to_bits(), bits, "{}", score);
        assert_eq!(encode_score(score), Some(score8), "encoding {}", score);
        let decoded = decode_score(score8).unwrap();
        assert_eq!(decoded.to_bits(), bits, "decoding {:016x}", score8);
    }
    // The table is in ascending score order, and so are its encodings.
    assert!(table.windows(2).all(|pair| pair[0].2 < pair[1].2));
}

#[test]
fn score_order_is_total_cmp_order_and_nan_has_no_encoding() {
    let mut rng = SplitMix64(0x5C0_7E5);
    let mut scores: Vec<f64> = vec![
        0.0, -0.0, 1.0, -1.0, 1.5, 0.1, 1e300, -1e300, f64::INFINITY, f64::NEG_INFINITY, f64::MIN, f64::MAX,
        f64::MIN_POSITIVE, -f64::MIN_POSITIVE, 5e-324, -5e-324,
    ];
    while scores.len() < 4000 {
        let score = f64::from_bits(rng.next());
        if !score.is_nan() {
            scores.push(score);
        }
    }
    for &score in &scores {
        let encoded = encode_score(score).unwrap();
        assert_eq!(decode_score(encoded).unwrap().to_bits(), score.to_bits(), "{:e} must round-trip bit for bit", score);
    }
    for pair in scores.windows(2) {
        assert_eq!(
            encode_score(pair[0]).unwrap().cmp(&encode_score(pair[1]).unwrap()),
            pair[0].total_cmp(&pair[1]),
            "{:e} against {:e}",
            pair[0],
            pair[1]
        );
    }
    // -0.0 sorts directly before +0.0 and stays distinct.
    assert_eq!(encode_score(-0.0).unwrap() + 1, encode_score(0.0).unwrap());

    for nan in [f64::NAN, -f64::NAN, f64::from_bits(0x7ff0000000000001), f64::from_bits(0xfff8000000000000)] {
        assert_eq!(encode_score(nan), None);
    }
    // The encodings a NaN would have are refused when read.
    for bits in [0x7ff8000000000000u64, 0x7ff0000000000001, 0x7fffffffffffffff] {
        assert_eq!(decode_score(bits ^ 0x8000000000000000), None, "positive NaN {:016x}", bits);
    }
    for bits in [0xfff8000000000000u64, 0xfff0000000000001, 0xffffffffffffffff] {
        assert_eq!(decode_score(!bits), None, "negative NaN {:016x}", bits);
    }
}

#[test]
fn strict_canonical_stream_ids() {
    assert_eq!(strict_stream_id(b"1700000000000-0"), Some(StreamId { ms: 1_700_000_000_000, seq: 0 }));
    assert_eq!(strict_stream_id(b"0-0"), Some(StreamId::MIN));
    assert_eq!(strict_stream_id(b"18446744073709551615-18446744073709551615"), Some(StreamId::MAX));
    for not_strict in ["5", "05-1", "+5-1", "5-01", "abc", "18446744073709551616-0", "5-18446744073709551616", "", "5-", "-5", "5-1-2", " 5-1", "5-1 ", "5-+1", "５-1"] {
        assert_eq!(strict_stream_id(not_strict.as_bytes()), None, "{:?}", not_strict);
    }
    assert_eq!(strict_stream_id(&[0xff, b'-', b'1']), None);
    // IDs order as the pair (ms, seq), not as text.
    assert!(strict_stream_id(b"9-0").unwrap() < strict_stream_id(b"10-0").unwrap());
    assert!(strict_stream_id(b"5-9").unwrap() < strict_stream_id(b"5-10").unwrap());
}

// ---------------------------------------------------------------------------
// Header record (specification section 7)
// ---------------------------------------------------------------------------

#[test]
fn header_kind_bytes() {
    let table: [(u8, ValueType, Encoding, &str); 12] = [
        (0x10, ValueType::String, Encoding::Raw, "string"),
        (0x60, ValueType::Json, Encoding::Raw, "json"),
        (0x21, ValueType::List, Encoding::Inline, "list"),
        (0x31, ValueType::Set, Encoding::Inline, "set"),
        (0x41, ValueType::Hash, Encoding::Inline, "hash"),
        (0x51, ValueType::ZSet, Encoding::Inline, "zset"),
        (0x71, ValueType::Stream, Encoding::Inline, "stream"),
        (0x22, ValueType::List, Encoding::PerElement, "list"),
        (0x32, ValueType::Set, Encoding::PerElement, "set"),
        (0x42, ValueType::Hash, Encoding::PerElement, "hash"),
        (0x52, ValueType::ZSet, Encoding::PerElement, "zset"),
        (0x72, ValueType::Stream, Encoding::PerElement, "stream"),
    ];
    for (byte, value_type, encoding, name) in table {
        assert_eq!(kind(value_type, encoding), byte);
        assert_eq!(value_type.name(), name);
        let record = [byte, 0x00, 0xAB, 0xCD];
        let header = Header::decode(&record).unwrap();
        assert_eq!((header.value_type, header.encoding), (value_type, encoding), "kind {:02x}", byte);
        assert_eq!(header.kind(), byte);
        assert_eq!(header.expiry_ms, None);
        assert!(!header.freeform);
        assert_eq!(header.body, &[0xAB, 0xCD]);
        assert_eq!(header.fixed_len(), 2);
    }
    // Every other kind byte is refused.
    let valid: Vec<u8> = table.iter().map(|row| row.0).collect();
    for byte in 0..=255u8 {
        if !valid.contains(&byte) {
            assert!(Header::decode(&[byte, 0x00, 0x00]).is_err(), "kind {:02x} must be refused", byte);
        }
    }
}

#[test]
fn header_flags_and_expiry() {
    // HAS_EXPIRY on every type.
    for kind_byte in [0x10u8, 0x60, 0x21, 0x31, 0x41, 0x51, 0x71, 0x22, 0x72] {
        let mut record = vec![kind_byte, 0x01];
        record.extend_from_slice(&hex("00 00 01 a3 18 5c 50 00"));
        record.extend_from_slice(b"body");
        let header = Header::decode(&record).unwrap();
        assert_eq!(header.expiry_ms, Some(1_800_000_000_000), "kind {:02x}", kind_byte);
        assert_eq!(header.body, b"body");
        assert_eq!(header.fixed_len(), 10);
        assert!(!header.is_expired(1_799_999_999_999));
        assert!(header.is_expired(1_800_000_000_000), "a value expires at its expiry time, not after it");
        assert!(header.is_expired(u64::MAX));
    }
    // Without an expiry nothing ever expires.
    assert!(!Header::decode(&[0x10, 0x00]).unwrap().is_expired(u64::MAX));
    // An expiry of 0 is already past at time 0.
    assert!(Header::decode(&hex("10 01 00 00 00 00 00 00 00 00")).unwrap().is_expired(0));

    // FREEFORM belongs to inline streams only.
    let freeform = Header::decode(&[0x71, 0x02, 0x00]).unwrap();
    assert!(freeform.freeform);
    assert_eq!(freeform.expiry_ms, None);
    let record = hex("71 03 00 00 00 00 00 00 00 07 00");
    let both = Header::decode(&record).unwrap();
    assert!(both.freeform);
    assert_eq!(both.expiry_ms, Some(7));
    for kind_byte in [0x10u8, 0x60, 0x21, 0x31, 0x41, 0x51, 0x22, 0x32, 0x42, 0x52, 0x72] {
        assert!(Header::decode(&[kind_byte, 0x02, 0x00]).is_err(), "FREEFORM on kind {:02x}", kind_byte);
    }

    // Unknown flag bits.
    for bit in 2..8 {
        let flags = 1u8 << bit;
        assert!(Header::decode(&[0x10, flags, 0x00]).is_err(), "flag bit {}", bit);
        assert!(Header::decode(&[0x71, flags | 0x02, 0x00]).is_err(), "flag bit {} with FREEFORM", bit);
    }

    // Truncation: no record, no flags, a cut expiry.
    assert!(Header::decode(&[]).is_err());
    assert!(Header::decode(&[0x10]).is_err());
    for len in 2..10 {
        let record = hex("10 01 00 00 01 a3 18 5c 50 00");
        assert!(Header::decode(&record[..len]).is_err(), "expiry cut to {} bytes", len - 2);
    }
    // A string or JSON value may be empty.
    assert_eq!(Header::decode(&[0x10, 0x00]).unwrap().body, b"");
}

#[test]
fn begin_record_writes_the_fixed_part() {
    assert_eq!(begin_record(ValueType::String, Encoding::Raw, false, None, 0), hex("10 00"));
    assert_eq!(
        begin_record(ValueType::String, Encoding::Raw, false, Some(1_800_000_000_000), 0),
        hex("10 01 00 00 01 a3 18 5c 50 00")
    );
    assert_eq!(begin_record(ValueType::Stream, Encoding::Inline, true, None, 0), hex("71 02"));
    assert_eq!(begin_record(ValueType::Stream, Encoding::Inline, true, Some(1), 0), hex("71 03 00 00 00 00 00 00 00 01"));
    assert_eq!(begin_record(ValueType::Hash, Encoding::Inline, false, None, 0), hex("41 00"));
}

// ---------------------------------------------------------------------------
// Inline bodies (specification section 8)
// ---------------------------------------------------------------------------

fn slices<'a>(items: &[&'a str]) -> Vec<&'a [u8]> {
    items.iter().map(|item| item.as_bytes()).collect()
}

#[test]
fn inline_golden_bodies() {
    // The bodies of the worked examples, without `kind` and `flags`.
    let mut list = Vec::new();
    inline::encode_list(&mut list, slices(&["c", "a", "b"]));
    assert_eq!(list, hex("03 01 63 01 61 01 62"));
    assert_eq!(inline::decode_list(&list).unwrap(), slices(&["c", "a", "b"]));
    assert_eq!(inline::list_len(slices(&["c", "a", "b"])), list.len());

    let mut set = Vec::new();
    inline::encode_set(&mut set, slices(&["a", "b"]));
    assert_eq!(set, hex("02 01 61 01 62"));
    assert_eq!(inline::decode_set(&set).unwrap(), slices(&["a", "b"]));

    let mut hash = Vec::new();
    inline::encode_hash(&mut hash, vec![(&b"age"[..], &b"30"[..]), (&b"name"[..], &b"John"[..])]);
    assert_eq!(hash, hex("02  03 61 67 65  02 33 30  04 6e 61 6d 65  04 4a 6f 68 6e"));
    assert_eq!(inline::decode_hash(&hash).unwrap(), vec![(&b"age"[..], &b"30"[..]), (&b"name"[..], &b"John"[..])]);

    let mut zset = Vec::new();
    let alice = (encode_score(100.0).unwrap(), &b"alice"[..]);
    let bob = (encode_score(200.0).unwrap(), &b"bob"[..]);
    inline::encode_zset(&mut zset, vec![alice, bob]);
    assert_eq!(zset, hex("02  c0 59 00 00 00 00 00 00  05 61 6c 69 63 65  c0 69 00 00 00 00 00 00  03 62 6f 62"));
    assert_eq!(inline::decode_zset(&zset).unwrap(), vec![alice, bob]);

    let entry = inline::StreamEntryRef { id: b"1700000000000-0", fields: vec![(&b"temp"[..], &b"21"[..])] };
    let mut stream = Vec::new();
    inline::encode_stream(&mut stream, std::slice::from_ref(&entry));
    assert_eq!(stream, hex("01  0f 31 37 30 30 30 30 30 30 30 30 30 30 30 2d 30  01  04 74 65 6d 70  02 32 31"));
    assert_eq!(inline::decode_stream(&stream, false).unwrap(), vec![entry.clone()]);
    assert_eq!(inline::decode_stream(&stream, true).unwrap(), vec![entry]);
}

#[test]
fn inline_empty_collections_and_empty_strings_round_trip() {
    assert_eq!(inline::decode_list(&[0x00]).unwrap(), Vec::<&[u8]>::new());
    assert_eq!(inline::decode_set(&[0x00]).unwrap(), Vec::<&[u8]>::new());
    assert!(inline::decode_hash(&[0x00]).unwrap().is_empty());
    assert!(inline::decode_zset(&[0x00]).unwrap().is_empty());
    assert!(inline::decode_stream(&[0x00], false).unwrap().is_empty());

    // Zero-length items, members, fields and values.
    assert_eq!(inline::decode_list(&hex("03 00 00 00")).unwrap(), slices(&["", "", ""]));
    assert_eq!(inline::decode_set(&hex("02 00 01 61")).unwrap(), slices(&["", "a"]));
    assert_eq!(inline::decode_hash(&hex("01 00 00")).unwrap(), vec![(&b""[..], &b""[..])]);
    let zero = encode_score(0.0).unwrap();
    assert_eq!(inline::decode_zset(&hex("01 80 00 00 00 00 00 00 00 00")).unwrap(), vec![(zero, &b""[..])]);
    // A stream entry with no fields, and one whose only field is empty.
    let body = hex("02  03 31 2d 30 00  03 32 2d 30 01 00 00");
    let entries = inline::decode_stream(&body, false).unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries[0].fields.is_empty());
    assert_eq!(entries[1].fields, vec![(&b""[..], &b""[..])]);
}

#[test]
fn inline_rejections() {
    let rejected: [(&str, fn(&[u8]) -> bool, &str); 29] = [
        // Lists.
        ("list: no count", |b| inline::decode_list(b).is_err(), ""),
        ("list: fewer entries than the count", |b| inline::decode_list(b).is_err(), "02 01 61"),
        ("list: bytes after the last entry", |b| inline::decode_list(b).is_err(), "01 01 61 00"),
        ("list: an entry longer than the record", |b| inline::decode_list(b).is_err(), "01 05 61"),
        ("list: a count in a longer form", |b| inline::decode_list(b).is_err(), "81 00 01 61"),
        ("list: a count far beyond the record", |b| inline::decode_list(b).is_err(), "ff ff ff ff ff ff ff ff ff 01"),
        // Sets.
        ("set: members out of order", |b| inline::decode_set(b).is_err(), "02 01 62 01 61"),
        ("set: a member twice", |b| inline::decode_set(b).is_err(), "02 01 61 01 61"),
        ("set: a prefix after the longer member", |b| inline::decode_set(b).is_err(), "02 02 61 61 01 61"),
        ("set: bytes after the last member", |b| inline::decode_set(b).is_err(), "01 01 61 01"),
        ("set: truncated", |b| inline::decode_set(b).is_err(), "02 01 61"),
        // Hashes.
        ("hash: fields out of order", |b| inline::decode_hash(b).is_err(), "02 01 62 01 31 01 61 01 32"),
        ("hash: a field twice", |b| inline::decode_hash(b).is_err(), "02 01 61 01 31 01 61 01 32"),
        ("hash: a field without a value", |b| inline::decode_hash(b).is_err(), "01 01 61"),
        ("hash: bytes after the last pair", |b| inline::decode_hash(b).is_err(), "01 01 61 01 31 ff"),
        // Sorted sets.
        ("zset: scores out of order", |b| inline::decode_zset(b).is_err(), "02  c0 69 00 00 00 00 00 00 01 61  c0 59 00 00 00 00 00 00 01 62"),
        ("zset: equal scores, members out of order", |b| inline::decode_zset(b).is_err(), "02  c0 59 00 00 00 00 00 00 01 62  c0 59 00 00 00 00 00 00 01 61"),
        ("zset: the same entry twice", |b| inline::decode_zset(b).is_err(), "02  c0 59 00 00 00 00 00 00 01 61  c0 59 00 00 00 00 00 00 01 61"),
        ("zset: a NaN score", |b| inline::decode_zset(b).is_err(), "01  ff f8 00 00 00 00 00 00 01 61"),
        ("zset: a negative NaN score", |b| inline::decode_zset(b).is_err(), "01  00 07 ff ff ff ff ff ff 01 61"),
        ("zset: a cut score", |b| inline::decode_zset(b).is_err(), "01  c0 59 00 00"),
        ("zset: bytes after the last entry", |b| inline::decode_zset(b).is_err(), "01  c0 59 00 00 00 00 00 00 01 61 00"),
        // Streams, without FREEFORM.
        ("stream: an ID that is not canonical", |b| inline::decode_stream(b, false).is_err(), "01  03 61 62 63 00"),
        ("stream: an ID with a leading zero", |b| inline::decode_stream(b, false).is_err(), "01  04 30 35 2d 31 00"),
        ("stream: IDs that do not increase", |b| inline::decode_stream(b, false).is_err(), "02  03 35 2d 30 00  03 35 2d 30 00"),
        ("stream: IDs that decrease", |b| inline::decode_stream(b, false).is_err(), "02  03 35 2d 30 00  03 34 2d 39 00"),
        ("stream: fewer fields than the count", |b| inline::decode_stream(b, false).is_err(), "01  03 35 2d 30 02  01 62 00"),
        ("stream: a field without a value", |b| inline::decode_stream(b, false).is_err(), "01  03 35 2d 30 01  01 62"),
        ("stream: bytes after the last entry", |b| inline::decode_stream(b, false).is_err(), "01  03 35 2d 30 00 00"),
    ];
    for (what, is_rejected, bytes) in rejected {
        assert!(is_rejected(&hex(bytes)), "{} ({:?}) must be refused", what, bytes);
    }

    // FREEFORM lifts the ID rules and nothing else.
    assert!(inline::decode_stream(&hex("01  03 61 62 63 00"), true).is_ok());
    assert!(inline::decode_stream(&hex("02  03 35 2d 30 00  03 35 2d 30 00"), true).is_ok());
    assert!(inline::decode_stream(&hex("02  03 35 2d 30 00  03 34 2d 39 00"), true).is_ok());
    assert!(inline::decode_stream(&hex("01  03 35 2d 30 02  01 62 00"), true).is_err());

    // The fields of a stream entry are in the order they were written, and
    // a field may be there more than once: neither is refused, with or
    // without FREEFORM, inline or as the value of an entry's own record.
    let (b, a, empty) = (&b"b"[..], &b"a"[..], &b""[..]);
    for freeform in [false, true] {
        let out_of_order = hex("01  03 35 2d 30 02  01 62 00  01 61 00");
        assert_eq!(inline::decode_stream(&out_of_order, freeform).unwrap()[0].fields, vec![(b, empty), (a, empty)]);
        let repeated = hex("01  03 35 2d 30 03  01 62 00  01 61 00  01 62 00");
        assert_eq!(
            inline::decode_stream(&repeated, freeform).unwrap()[0].fields,
            vec![(b, empty), (a, empty), (b, empty)]
        );
    }
    assert_eq!(inline::decode_fields(&hex("03  01 62 00  01 61 00  01 62 00")).unwrap(), vec![(b, empty), (a, empty), (b, empty)]);
    assert!(inline::decode_fields(&hex("00")).unwrap().is_empty());
    for refused in ["", "01", "01 01 62", "02 01 62 00", "01 01 62 00 00", "ff ff ff ff ff ff ff ff ff 01"] {
        assert!(inline::decode_fields(&hex(refused)).is_err(), "{:?}", refused);
    }
    // A hash body has the same layout and keeps its rules.
    assert!(inline::decode_hash(&hex("02  01 62 00  01 61 00")).is_err());
    assert!(inline::decode_stream(&hex("01  03 35 2d 30 00 00"), true).is_err());

    // One member with two scores is ordered correctly, so the order check
    // alone accepts it; the uniqueness check is what catches it.
    let twice = [(encode_score(1.0).unwrap(), &b"a"[..]), (encode_score(2.0).unwrap(), &b"a"[..])];
    assert!(!inline::zset_members_are_unique(&twice));
    let once = [(encode_score(1.0).unwrap(), &b"a"[..]), (encode_score(1.0).unwrap(), &b"b"[..])];
    assert!(inline::zset_members_are_unique(&once));
    let mut body = Vec::new();
    inline::encode_zset(&mut body, twice.to_vec());
    assert_eq!(inline::decode_zset(&body).is_err(), cfg!(debug_assertions), "decoding checks uniqueness in debug builds only");
}

// ---------------------------------------------------------------------------
// A hand-written pseudo-random generator (SplitMix64), for the round-trip
// and fuzz tests.
// ---------------------------------------------------------------------------

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn bytes(&mut self, max_len: u64) -> Vec<u8> {
        let len = self.below(max_len + 1);
        (0..len).map(|_| self.next() as u8).collect()
    }

    /// A short string from a small alphabet, so that collisions and shared
    /// prefixes are common.
    fn word(&mut self) -> Vec<u8> {
        let len = self.below(4);
        (0..len).map(|_| b"ab\0\xff"[self.below(4) as usize]).collect()
    }

    fn score(&mut self) -> u64 {
        let pool = [0.0, -0.0, 1.0, -1.0, 1.5, f64::INFINITY, f64::NEG_INFINITY, 1e300];
        encode_score(pool[self.below(pool.len() as u64) as usize]).unwrap()
    }
}

/// A valid body of each inline type, built from random content.
fn random_bodies(rng: &mut SplitMix64) -> [Vec<u8>; 5] {
    let mut list = Vec::new();
    let items: Vec<Vec<u8>> = (0..rng.below(6)).map(|_| rng.word()).collect();
    inline::encode_list(&mut list, items.iter().map(|item| item.as_slice()));

    let members: std::collections::BTreeSet<Vec<u8>> = (0..rng.below(6)).map(|_| rng.word()).collect();
    let mut set = Vec::new();
    inline::encode_set(&mut set, members.iter().map(|member| member.as_slice()).collect::<Vec<_>>());

    let pairs: BTreeMap<Vec<u8>, Vec<u8>> = (0..rng.below(6)).map(|_| (rng.word(), rng.word())).collect();
    let mut hash = Vec::new();
    inline::encode_hash(&mut hash, pairs.iter().map(|(field, value)| (field.as_slice(), value.as_slice())).collect::<Vec<_>>());

    let scores: BTreeMap<Vec<u8>, u64> = (0..rng.below(6)).map(|_| (rng.word(), rng.score())).collect();
    let mut entries: Vec<(u64, &[u8])> = scores.iter().map(|(member, score8)| (*score8, member.as_slice())).collect();
    entries.sort();
    let mut zset = Vec::new();
    inline::encode_zset(&mut zset, entries);

    let mut stream = Vec::new();
    let count = rng.below(4);
    put_varint(&mut stream, count);
    let mut ms = 0;
    for _ in 0..count {
        ms += 1 + rng.below(1000);
        let id = format!("{}-{}", ms, rng.below(3));
        let fields: BTreeMap<Vec<u8>, Vec<u8>> = (0..rng.below(4)).map(|_| (rng.word(), rng.word())).collect();
        inline::put_stream_entry(
            &mut stream,
            id.as_bytes(),
            fields.iter().map(|(field, value)| (field.as_slice(), value.as_slice())).collect::<Vec<_>>(),
        );
    }
    [list, set, hash, zset, stream]
}

/// Decode `body` as inline type `which` and, if it decodes, encode it again.
fn reencode(which: usize, body: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let mut out = Vec::new();
    match which {
        0 => inline::encode_list(&mut out, inline::decode_list(body)?),
        1 => inline::encode_set(&mut out, inline::decode_set(body)?),
        2 => inline::encode_hash(&mut out, inline::decode_hash(body)?),
        3 => inline::encode_zset(&mut out, inline::decode_zset(body)?),
        4 => inline::encode_stream(&mut out, &inline::decode_stream(body, false)?),
        _ => inline::encode_stream(&mut out, &inline::decode_stream(body, true)?),
    }
    Ok(out)
}

#[test]
fn inline_bodies_round_trip() {
    let mut rng = SplitMix64(0x1234_5678);
    for round in 0..5_000 {
        for (which, body) in random_bodies(&mut rng).iter().enumerate() {
            assert_eq!(reencode(which, body).as_ref(), Ok(body), "round {}, type {}", round, which);
            // Every valid body with one byte more or one byte less is refused.
            let mut longer = body.clone();
            longer.push(rng.next() as u8);
            assert!(reencode(which, &longer).is_err(), "round {}, type {}: a trailing byte was accepted", round, which);
            assert!(reencode(which, &body[..body.len() - 1]).is_err(), "round {}, type {}: a cut body was accepted", round, which);
        }
    }
}

/// The types that have a per-element header body.
const COLLECTION_TYPES: [ValueType; 5] =
    [ValueType::List, ValueType::Set, ValueType::Hash, ValueType::ZSet, ValueType::Stream];

/// A valid per-element header body of each collection type, in the order of
/// [`COLLECTION_TYPES`].
fn random_per_element_bodies(rng: &mut SplitMix64) -> [Vec<u8>; 5] {
    let cid = |rng: &mut SplitMix64| match rng.below(4) {
        0 => 1 + rng.below(5),
        1 => u64::MAX - 1 - rng.below(3),
        _ => 1 + rng.next() % (u64::MAX - 1),
    };
    let count = |rng: &mut SplitMix64| match rng.below(3) {
        0 => 1 + rng.below(127),
        1 => 128 + rng.below(100_000),
        _ => 1 + rng.next() % u64::MAX,
    };
    let mut counted = || {
        let mut body = cid(rng).to_be_bytes().to_vec();
        put_varint(&mut body, count(rng));
        body
    };
    let (set, hash, zset) = (counted(), counted(), counted());
    let head = rng.next() % u64::MAX;
    let tail = head + 1 + rng.next() % (u64::MAX - head);
    let list = [cid(rng).to_be_bytes(), head.to_be_bytes(), tail.to_be_bytes()].concat();
    let mut stream = cid(rng).to_be_bytes().to_vec();
    put_varint(&mut stream, count(rng));
    stream.extend(rng.next().to_be_bytes());
    stream.extend(rng.next().to_be_bytes());
    [list, set, hash, zset, stream]
}

/// Decode `body` as the per-element header body of a type and, if it
/// decodes, encode it again.
fn reencode_per_element(value_type: ValueType, body: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let mut out = Vec::new();
    PerElementBody::decode(value_type, body)?.encode(&mut out);
    Ok(out)
}

/// Classify `key` and build the key of what it was classified as: the same
/// bytes, or `None` for a class that has no builder.
fn rebuild_key(key: &[u8]) -> Option<Vec<u8>> {
    match keys::classify(key) {
        KeyClass::Element { cid, part, suffix } => Some(keys::element_key(cid, part, suffix)),
        KeyClass::Directory { user_key } => Some(keys::directory_key(user_key)),
        KeyClass::Graveyard { cid } => Some(keys::graveyard_key(cid).to_vec()),
        KeyClass::Marker => Some(FORMAT_MARKER_KEY.to_vec()),
        KeyClass::NextCid => Some(keys::NEXT_CID_KEY.to_vec()),
        KeyClass::Header | KeyClass::Unknown => None,
    }
}

#[test]
fn per_element_bodies_round_trip() {
    let mut rng = SplitMix64(0x0E1E_3E47);
    for round in 0..5_000 {
        for (value_type, body) in COLLECTION_TYPES.into_iter().zip(random_per_element_bodies(&mut rng)) {
            assert_eq!(reencode_per_element(value_type, &body), Ok(body.clone()), "round {}, {:?}", round, value_type);
            // The same body inside a header record, with and without an expiry.
            for expiry in [None, Some(rng.next())] {
                let mut record = begin_record(value_type, Encoding::PerElement, false, expiry, body.len());
                record.extend(&body);
                let header = Header::decode(&record).unwrap();
                let decoded = header.per_element().unwrap().expect("a per-element header has a body");
                assert_eq!(decoded, PerElementBody::decode(value_type, &body).unwrap());
                assert_eq!(decoded.cid().to_be_bytes(), body[..8]);
            }
            // Every valid body with one byte more or one byte less is refused.
            let mut longer = body.clone();
            longer.push(rng.next() as u8);
            assert!(reencode_per_element(value_type, &longer).is_err(), "round {}, {:?}: a trailing byte was accepted", round, value_type);
            assert!(reencode_per_element(value_type, &body[..body.len() - 1]).is_err(), "round {}, {:?}: a cut body was accepted", round, value_type);
        }
    }
}

/// The decoders must never panic, whatever the bytes, and whatever they
/// accept must be in the one canonical form: encoding it again gives the
/// same bytes. That holds for inline bodies, for per-element header bodies,
/// for the keys of internal records and for the collection ID record.
#[test]
fn decoders_survive_arbitrary_bytes() {
    let mut rng = SplitMix64(0xF022_F022);
    let mut accepted = [0usize; 6];
    let mut accepted_per_element = [0usize; 5];
    // Element, directory and graveyard keys that were recognized.
    let mut accepted_keys = [0usize; 3];
    let mut accepted_counters = 0usize;
    let mut check = |bytes: &[u8], accepted: &mut [usize; 6]| {
        let _ = Header::decode(bytes);
        let mut reader = Reader::new(bytes);
        let _ = reader.varint();
        let _ = reader.bstr();
        let _ = reader.u64be();
        let _ = strict_stream_id(bytes);
        for (which, count) in accepted.iter_mut().enumerate() {
            if let Ok(again) = reencode(which, bytes) {
                assert_eq!(again, bytes, "type {} accepted a body that is not in canonical form", which);
                *count += 1;
            }
        }
        // The bytes as a per-element header body of each type, and as a
        // whole header record.
        for (which, value_type) in COLLECTION_TYPES.into_iter().enumerate() {
            if let Ok(again) = reencode_per_element(value_type, bytes) {
                assert_eq!(again, bytes, "{:?} accepted a per-element body that is not in canonical form", value_type);
                accepted_per_element[which] += 1;
            }
        }
        if let Ok(header) = Header::decode(bytes) {
            if let Ok(Some(body)) = header.per_element() {
                let mut again = begin_record(header.value_type, header.encoding, header.freeform, header.expiry_ms, 0);
                body.encode(&mut again);
                assert_eq!(again, bytes, "a per-element header record was accepted that is not in canonical form");
            }
        }
        // The bytes as a key: an element, directory or graveyard key that
        // is recognized is exactly the key its parts build.
        for prefix in [&[][..], &[0x00, 0x01], &[0x00, 0x02], &[0x00, 0x03], &[0x00]] {
            let key = [prefix, bytes].concat();
            match keys::classify(&key) {
                KeyClass::Element { .. } => accepted_keys[0] += 1,
                KeyClass::Directory { .. } => accepted_keys[1] += 1,
                KeyClass::Graveyard { .. } => accepted_keys[2] += 1,
                KeyClass::Header => assert_ne!(key.first(), Some(&0x00), "a reserved key was taken for a user key"),
                KeyClass::Marker | KeyClass::NextCid | KeyClass::Unknown => {}
            }
            if let Some(again) = rebuild_key(&key) {
                assert_eq!(again, key, "a key was recognized that its parts do not rebuild");
            }
        }
        // The bytes as the collection ID record.
        if let Some(next) = decode_next_cid(bytes) {
            assert_eq!(encode_next_cid(next), bytes);
            accepted_counters += 1;
        }
    };
    for _ in 0..60_000 {
        // Pure noise, biased towards small numbers so that counts and
        // lengths are often plausible.
        let len = rng.below(40);
        let noise: Vec<u8> = (0..len)
            .map(|_| match rng.below(4) {
                0 => rng.below(4) as u8,
                1 => rng.below(128) as u8,
                _ => rng.next() as u8,
            })
            .collect();
        check(&noise, &mut accepted);
    }
    for _ in 0..12_000 {
        // Valid bodies with a few bytes changed, removed or added.
        for body in random_bodies(&mut rng) {
            let mut mutated = body;
            for _ in 0..1 + rng.below(3) {
                match rng.below(4) {
                    0 if !mutated.is_empty() => {
                        let at = rng.below(mutated.len() as u64) as usize;
                        mutated[at] = rng.next() as u8;
                    }
                    1 if !mutated.is_empty() => {
                        let at = rng.below(mutated.len() as u64) as usize;
                        mutated[at] ^= 1 << rng.below(8);
                    }
                    2 if !mutated.is_empty() => {
                        let at = rng.below(mutated.len() as u64) as usize;
                        mutated.remove(at);
                    }
                    _ => {
                        let at = rng.below(mutated.len() as u64 + 1) as usize;
                        mutated.insert(at, rng.next() as u8);
                    }
                }
            }
            check(&mutated, &mut accepted);
        }
        // Valid per-element bodies, whole and with a few bytes changed,
        // removed or added.
        for body in random_per_element_bodies(&mut rng) {
            let mut mutated = body;
            for _ in 0..rng.below(3) {
                match rng.below(3) {
                    0 => {
                        let at = rng.below(mutated.len() as u64) as usize;
                        mutated[at] = [0x00, 0x01, 0x7f, 0x80, 0xff][rng.below(5) as usize];
                    }
                    1 if mutated.len() > 1 => {
                        let at = rng.below(mutated.len() as u64) as usize;
                        mutated.remove(at);
                    }
                    _ => {
                        let at = rng.below(mutated.len() as u64 + 1) as usize;
                        mutated.insert(at, rng.next() as u8);
                    }
                }
            }
            check(&mutated, &mut accepted);
        }
    }
    drop(check);
    // The inputs were not all rejected out of hand.
    for (which, count) in accepted.iter().enumerate() {
        assert!(*count > 100, "type {} accepted only {} of the inputs; the fuzz inputs are too wild", which, count);
    }
    for (which, count) in accepted_per_element.iter().enumerate() {
        assert!(*count > 1000, "{:?} accepted only {} per-element bodies", COLLECTION_TYPES[which], count);
    }
    for (which, count) in accepted_keys.iter().enumerate() {
        assert!(*count > 1000, "only {} keys of class {} were recognized", count, which);
    }
    assert!(accepted_counters > 100, "only {} inputs were accepted as the collection ID record", accepted_counters);
}

/// Every command, against records that are arbitrary bytes: no panic, and a
/// record that does not decode is reported with its key. The records
/// include per-element headers that point at element records which are
/// themselves arbitrary, directory records that point anywhere, and
/// reserved records of no known kind. The consistency checker reads all of
/// it without panicking and reports it.
#[tokio::test]
async fn commands_survive_arbitrary_records() {
    let mut rng = SplitMix64(0xBAD_C0DE);
    let mut db = TestDb::new();
    let kinds = [0x10u8, 0x60, 0x21, 0x31, 0x41, 0x51, 0x71, 0x22, 0x32, 0x42, 0x52, 0x72, 0x00, 0x11, 0xff];
    let mut corrupt_replies = 0;
    let mut clean_replies = 0;
    let mut problems_reported = 0;
    for round in 0..6 {
        db.close();
        let keys: Vec<String> = (0..150).map(|i| format!("fuzz{}", i)).collect();
        {
            let raw = raw_open(&db.path);
            // Element records under a few small collection IDs, in every
            // part, with suffixes and values of any bytes.
            for _ in 0..400 {
                let key = keys::element_key(1 + rng.below(6), [0u8, 0, 0, 1, 2, 0xff][rng.below(6) as usize], &rng.bytes(6));
                let value = if rng.below(2) == 0 { Vec::new() } else { rng.bytes(12) };
                raw.put(key, value).unwrap();
            }
            // Directory records for some of the keys, right or wrong, and
            // reserved records that are no record at all. The marker and
            // the collection ID record are left alone.
            for _ in 0..60 {
                let name = &keys[rng.below(keys.len() as u64) as usize];
                let value = if rng.below(4) == 0 { rng.bytes(9) } else { (1 + rng.below(6)).to_be_bytes().to_vec() };
                raw.put(keys::directory_key(name.as_bytes()), value).unwrap();
            }
            for _ in 0..20 {
                let key = [&[0x00, [0x01u8, 0x02, 0x03, 0x04, 0x7f][rng.below(5) as usize]][..], &rng.bytes(10)].concat();
                raw.put(key, rng.bytes(4)).unwrap();
            }
            for key in &keys {
                let mut record = match rng.below(4) {
                    // A per-element header of some type over one of the
                    // small collection IDs, whole or damaged.
                    3 => {
                        let which = rng.below(5) as usize;
                        let mut body = random_per_element_bodies(&mut rng)[which].clone();
                        body[..8].copy_from_slice(&(1 + rng.below(6)).to_be_bytes());
                        if rng.below(4) == 0 {
                            let at = rng.below(body.len() as u64) as usize;
                            body[at] = rng.next() as u8;
                        }
                        let mut record = begin_record(COLLECTION_TYPES[which], Encoding::PerElement, false, None, body.len());
                        record.extend(body);
                        record
                    }
                    // A plausible header, then noise or a damaged valid body.
                    0 => {
                        let mut record = vec![kinds[rng.below(kinds.len() as u64) as usize], [0u8, 0, 0, 1, 2, 3, 4][rng.below(7) as usize]];
                        record.extend(rng.bytes(30));
                        record
                    }
                    1 => {
                        let which = rng.below(5) as usize;
                        let mut record = vec![[0x21u8, 0x31, 0x41, 0x51, 0x71][which], 0x00];
                        let mut body = random_bodies(&mut rng)[which].clone();
                        if !body.is_empty() && rng.below(2) == 0 {
                            let at = rng.below(body.len() as u64) as usize;
                            body[at] = rng.next() as u8;
                        }
                        record.extend(body);
                        record
                    }
                    _ => rng.bytes(24),
                };
                if rng.below(10) == 0 {
                    record.truncate(rng.below(3) as usize);
                }
                raw.put(key.as_bytes(), &record).unwrap();
            }
        }
        db.reopen();
        for name in &keys {
            let k = || name.clone();
            let requests = vec![
                Request::Type { key: k() },
                Request::Exists { keys: vec![k(), k()] },
                Request::Get { key: k() },
                Request::LRange { key: k(), start: 0, stop: -1 },
                Request::LLen { key: k() },
                Request::SMembers { key: k() },
                Request::SIsMember { key: k(), member: key("a") },
                Request::SCard { key: k() },
                Request::HGet { key: k(), field: key("a") },
                Request::HGetAll { key: k() },
                Request::HExists { key: k(), field: key("a") },
                Request::ZRange { key: k(), start: 0, stop: -1, with_scores: true },
                Request::ZScore { key: k(), member: key("a") },
                Request::ZCard { key: k() },
                Request::JsonGet { key: k(), path: key("$") },
                Request::XRange { key: k(), start: key("-"), end: key("+"), count: None },
                Request::XRange { key: k(), start: key("0"), end: key("5"), count: Some(1) },
                Request::XLen { key: k() },
                // Writes, each of which may or may not apply.
                Request::Append { key: k(), value: key("x") },
                Request::Incr { key: k() },
                Request::LPush { key: k(), values: vec![key("x")] },
                Request::RPop { key: k(), count: None },
                Request::LPop { key: k(), count: None },
                Request::SAdd { key: k(), members: vec![key("x")] },
                Request::SRem { key: k(), members: vec![key("x")] },
                Request::HSet { key: k(), field: key("x"), value: key("y") },
                Request::HDel { key: k(), fields: vec![key("x")] },
                Request::ZAdd { key: k(), members: vec![(1.0, key("x"))] },
                Request::ZRem { key: k(), members: vec![key("x")] },
                Request::JsonSet { key: k(), path: key("$"), value: key("1") },
                Request::JsonDel { key: k(), path: key("$") },
                Request::XAdd { key: k(), id: key("*"), fields: vec![(key("f"), key("v"))] },
            ];
            for request in requests {
                let reply = db.run(request.clone()).await;
                if let Response::Error(message) = &reply {
                    if message.contains("Corrupt or unsupported record") {
                        assert!(message.contains(&format!("{:?}", name)), "the error must name the key: {}", message);
                        corrupt_replies += 1;
                        continue;
                    }
                }
                clean_replies += 1;
            }
            // The whole-value path used by embedders and tools.
            let _ = db.storage().get(name).await;
            let _ = db.storage().get_type(name).await;
            // Deleting and overwriting always work on an inline or raw value
            // and on a record whose header decodes.
            let _ = db.run(Request::Del { keys: vec![k()] }).await;
            if round % 2 == 0 {
                let _ = db.run(Request::Set { key: k(), value: key("fresh") }).await;
            }
            // The checker reads whatever state the commands left.
            if name.ends_with('7') {
                problems_reported += db.storage().check().unwrap().expect("a format-2 database").problems.len();
            }
        }
    }
    assert!(corrupt_replies > 1000, "only {} replies reported corruption; the records are too tame", corrupt_replies);
    assert!(clean_replies > 1000, "only {} replies came from records that decode; the records are too wild", clean_replies);
    assert!(problems_reported > 1000, "the checker reported only {} problems in a database full of them", problems_reported);
}

// ---------------------------------------------------------------------------
// Worked examples (specification section 23): what commands write
// ---------------------------------------------------------------------------

#[tokio::test]
async fn commands_write_the_golden_records() {
    let mut db = TestDb::new();

    // 23.1
    assert_eq!(db.cmd("SET name Alice").await, Response::Ok);
    assert_eq!(db.raw("name"), Some(hex("10 00 41 6c 69 63 65")));

    // 23.2
    assert_eq!(db.run(Request::JsonSet { key: key("j"), path: key("$"), value: key(r#"{"a":1}"#) }).await, Response::Ok);
    assert_eq!(db.raw("j"), Some(hex("60 00 7b 22 61 22 3a 31 7d")));

    // 23.3
    assert_eq!(db.cmd("RPUSH mylist a b").await, Response::Integer(2));
    assert_eq!(db.cmd("LPUSH mylist c").await, Response::Integer(3));
    assert_eq!(db.raw("mylist"), Some(hex("21 00 03 01 63 01 61 01 62")));
    assert_eq!(db.cmd("LRANGE mylist 0 -1").await, texts(&["c", "a", "b"]));

    // 23.5
    assert_eq!(db.cmd("SADD tags b a").await, Response::Integer(2));
    assert_eq!(db.raw("tags"), Some(hex("31 00 02 01 61 01 62")));

    // 23.6
    assert_eq!(db.cmd("HSET user:1 name John").await, Response::Integer(1));
    assert_eq!(db.cmd("HSET user:1 age 30").await, Response::Integer(1));
    assert_eq!(db.raw("user:1"), Some(hex("41 00 02  03 61 67 65  02 33 30  04 6e 61 6d 65  04 4a 6f 68 6e")));

    // 23.7
    assert_eq!(db.cmd("ZADD lb 200 bob 100 alice").await, Response::Integer(2));
    assert_eq!(
        db.raw("lb"),
        Some(hex("51 00 02  c0 59 00 00 00 00 00 00  05 61 6c 69 63 65  c0 69 00 00 00 00 00 00  03 62 6f 62"))
    );

    // 23.8, first record.
    assert_eq!(db.cmd("XADD ev 1700000000000-0 temp 21").await, text("1700000000000-0"));
    assert_eq!(
        db.raw("ev"),
        Some(hex("71 00 01  0f 31 37 30 30 30 30 30 30 30 30 30 30 30 2d 30  01  04 74 65 6d 70  02 32 31"))
    );

    // 23.9: the marker of a format-2 database.
    let stored = raw_dump(&{
        db.close();
        db.path.clone()
    });
    assert_eq!(FORMAT_MARKER_KEY, hex("00 64 69 73 6b 64 62 00 66 6f 72 6d 61 74").as_slice());
    assert_eq!(stored[0], (FORMAT_MARKER_KEY.to_vec(), hex("44 4b 44 42  02 00 00 00  02 00 00 00")));
    // One record per key and the marker: no other internal record exists.
    let keys: Vec<String> = stored.iter().skip(1).map(|(key, _)| String::from_utf8(key.clone()).unwrap()).collect();
    assert_eq!(keys, ["ev", "j", "lb", "mylist", "name", "tags", "user:1"]);
}

/// The layout of format 2 is frozen: it is the format new databases are
/// created in, and a database written today must stay readable. This writes
/// a small fixed value of every type, in both encodings, with the commands a
/// client would use, and compares every record RocksDB then holds, key and
/// value, with bytes written down here.
///
/// If this test fails, the change under test altered what is stored. Do not
/// update the bytes: databases with the old ones exist. A layout change
/// needs a new format version and a migration.
#[tokio::test]
async fn the_format_2_layout_is_frozen() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    // More than two entries make a collection per-element. The thresholds
    // are a setting, not part of the layout; small ones keep the table
    // below short.
    let options = StorageOptions { inline_max_entries: 2, ..StorageOptions::default() };
    assert_eq!(options.new_database_format, 2, "the frozen layout is the one a new database gets");
    {
        let storage = Arc::new(RocksDBStorage::with_options(&path, &options).unwrap());
        assert_eq!(storage.format(), marker(2, 2));
        let executor = CommandExecutor::with_clock(storage.clone(), Arc::new(ManualClock::new(1_700_000_000_000)));
        let args = |line: &[&str]| Request::from_args(line.iter().map(|arg| arg.to_string()).collect()).unwrap();
        for line in [
            // Strings and JSON are always one record.
            &["SET", "s", "hi"][..],
            &["SET", "", ""],
            &["INCR", "n"],
            &["JSON.SET", "j", "$", " {\"b\": 1, \"a\": [true, null]} "],
            // Inline: the whole collection in the record of its key.
            &["RPUSH", "l", "a", "b"],
            &["SADD", "st", "b", "a"],
            &["HSET", "h", "name", "John"],
            &["ZADD", "z", "200", "bob", "-0", "zero"],
            &["XADD", "x", "*", "f", "v"],
            // Fields are stored in the order written, repeats included.
            &["XADD", "x", "1700000000000-5", "z", "1", "a", "2", "z", "3"],
            // Per-element: a header, a directory record and one record per
            // element (two for a sorted set), in this order of creation.
            &["RPUSH", "L", "a", "b", "c"],
            &["LPUSH", "L", "z"],
            &["SADD", "S", "c", "a", ""],
            &["HSET", "H", "name", "John"],
            &["HSET", "H", "age", "30"],
            &["HSET", "H", "", ""],
            &["ZADD", "Z", "200", "bob", "-1.5", "alice", "-0", "zero", "inf", "top"],
            &["XADD", "X", "1700000000000-0", "temp", "21"],
            &["XADD", "X", "1700000000000-1", "b", "2", "a", "1"],
            &["XADD", "X", "1700000000001-0", "", ""],
            &["XADD", "X", "1700000000001-1", "b", "1", "a", "2", "b", "1"],
            // Leave nothing behind but a used collection ID.
            &["SET", "gone", "x"],
            &["DEL", "gone"],
            &["SADD", "emptied", "a", "b", "c"],
            &["DEL", "emptied"],
        ] {
            let reply = executor.execute(args(line)).await.unwrap();
            assert!(!matches!(reply, Response::Error(_)), "{:?}: {:?}", line, reply);
        }
        // A stream with an ID that is not one can only come from format-1
        // data, through a migration or `Storage::set`.
        let entry = |id: &str, value: &str| StreamEntry {
            id: id.to_string(),
            timestamp: UNIX_EPOCH,
            fields: vec![("f".to_string(), value.to_string())],
        };
        storage.set("xf", DataType::Stream(vec![entry("7-0", "1"), entry("abc", "2")])).await.unwrap();
        // `ZADD` stores a score of `-0` as `0` (see `z` and `Z`). A `-0`
        // can only come from data written before it did; its encoding,
        // which sorts below `0`, stays readable.
        let minus_zero: BTreeMap<String, f64> = [("neg".to_string(), -0.0)].into_iter().collect();
        storage.set("zn", DataType::SortedSet(minus_zero)).await.unwrap();
    }

    // Every record, in key order: (what it is, key, value).
    let expected: [(&str, &str, &str); 45] = [
        // The empty key sorts before the reserved namespace.
        ("string, empty key and value", "", "10 00"),
        // Elements: 00 01, collection ID (8 bytes), part, then the element.
        // A list element is at a 64-bit position that starts in the middle.
        ("L[0], pushed left", "00 01  00 00 00 00 00 00 00 01  00  7f ff ff ff ff ff ff ff", "7a"),
        ("L[1]", "00 01  00 00 00 00 00 00 00 01  00  80 00 00 00 00 00 00 00", "61"),
        ("L[2]", "00 01  00 00 00 00 00 00 00 01  00  80 00 00 00 00 00 00 01", "62"),
        ("L[3]", "00 01  00 00 00 00 00 00 00 01  00  80 00 00 00 00 00 00 02", "63"),
        ("S member, empty", "00 01  00 00 00 00 00 00 00 02  00", ""),
        ("S member a", "00 01  00 00 00 00 00 00 00 02  00  61", ""),
        ("S member c", "00 01  00 00 00 00 00 00 00 02  00  63", ""),
        ("H field, empty name and value", "00 01  00 00 00 00 00 00 00 03  00", ""),
        ("H field age", "00 01  00 00 00 00 00 00 00 03  00  61 67 65", "33 30"),
        ("H field name", "00 01  00 00 00 00 00 00 00 03  00  6e 61 6d 65", "4a 6f 68 6e"),
        // A sorted set has two parts: member to score, and score then member.
        ("Z alice = -1.5", "00 01  00 00 00 00 00 00 00 04  00  61 6c 69 63 65", "40 07 ff ff ff ff ff ff"),
        ("Z bob = 200", "00 01  00 00 00 00 00 00 00 04  00  62 6f 62", "c0 69 00 00 00 00 00 00"),
        ("Z top = inf", "00 01  00 00 00 00 00 00 00 04  00  74 6f 70", "ff f0 00 00 00 00 00 00"),
        ("Z zero = 0, given as -0", "00 01  00 00 00 00 00 00 00 04  00  7a 65 72 6f", "80 00 00 00 00 00 00 00"),
        ("Z index -1.5 alice", "00 01  00 00 00 00 00 00 00 04  01  40 07 ff ff ff ff ff ff  61 6c 69 63 65", ""),
        ("Z index 0 zero", "00 01  00 00 00 00 00 00 00 04  01  80 00 00 00 00 00 00 00  7a 65 72 6f", ""),
        ("Z index 200 bob", "00 01  00 00 00 00 00 00 00 04  01  c0 69 00 00 00 00 00 00  62 6f 62", ""),
        ("Z index inf top", "00 01  00 00 00 00 00 00 00 04  01  ff f0 00 00 00 00 00 00  74 6f 70", ""),
        // A stream entry is at its ID, milliseconds then sequence number;
        // its value is the number of fields and the fields in the order
        // they were written, a field as often as it was written.
        (
            "X 1700000000000-0",
            "00 01  00 00 00 00 00 00 00 05  00  00 00 01 8b cf e5 68 00  00 00 00 00 00 00 00 00",
            "01  04 74 65 6d 70  02 32 31",
        ),
        (
            "X 1700000000000-1",
            "00 01  00 00 00 00 00 00 00 05  00  00 00 01 8b cf e5 68 00  00 00 00 00 00 00 00 01",
            "02  01 62  01 32  01 61  01 31",
        ),
        (
            "X 1700000000001-0",
            "00 01  00 00 00 00 00 00 00 05  00  00 00 01 8b cf e5 68 01  00 00 00 00 00 00 00 00",
            "01  00  00",
        ),
        (
            "X 1700000000001-1",
            "00 01  00 00 00 00 00 00 00 05  00  00 00 01 8b cf e5 68 01  00 00 00 00 00 00 00 01",
            "03  01 62  01 31  01 61  01 32  01 62  01 31",
        ),
        // Directory: 00 02, user key, to the collection ID.
        ("directory H", "00 02  48", "00 00 00 00 00 00 00 03"),
        ("directory L", "00 02  4c", "00 00 00 00 00 00 00 01"),
        ("directory S", "00 02  53", "00 00 00 00 00 00 00 02"),
        ("directory X", "00 02  58", "00 00 00 00 00 00 00 05"),
        ("directory Z", "00 02  5a", "00 00 00 00 00 00 00 04"),
        ("the format marker", "00 64 69 73 6b 64 62 00 66 6f 72 6d 61 74", "44 4b 44 42  02 00 00 00  02 00 00 00"),
        // Collection IDs are handed out in blocks of 1024: 1 to 6 were
        // used (6 by the set that was deleted), and the next block starts
        // at 1025.
        ("the next collection ID", "00 64 69 73 6b 64 62 00 6e 65 78 74 5f 63 69 64", "00 00 00 00 00 00 04 01"),
        // Per-element headers: kind, flags, collection ID, then the count
        // (a list: head and tail positions; a stream: count and last ID).
        ("H header", "48", "42 00  00 00 00 00 00 00 00 03  03"),
        ("L header", "4c", "22 00  00 00 00 00 00 00 00 01  7f ff ff ff ff ff ff ff  80 00 00 00 00 00 00 03"),
        ("S header", "53", "32 00  00 00 00 00 00 00 00 02  03"),
        (
            "X header",
            "58",
            "72 00  00 00 00 00 00 00 00 05  04  00 00 01 8b cf e5 68 01  00 00 00 00 00 00 00 01",
        ),
        ("Z header", "5a", "52 00  00 00 00 00 00 00 00 04  04"),
        // Inline values: kind, flags, then the whole value.
        ("h, inline hash", "68", "41 00 01  04 6e 61 6d 65  04 4a 6f 68 6e"),
        ("j, JSON as canonical text", "6a", "60 00  7b 22 61 22 3a 5b 74 72 75 65 2c 6e 75 6c 6c 5d 2c 22 62 22 3a 31 7d"),
        ("l, inline list", "6c", "21 00 02  01 61  01 62"),
        ("n, a counter is its decimal text", "6e", "10 00  31"),
        ("s, string", "73", "10 00  68 69"),
        ("st, inline set in byte order", "73 74", "31 00 02  01 61  01 62"),
        (
            "x, inline stream",
            "78",
            "71 00 02  0f 31 37 30 30 30 30 30 30 30 30 30 30 30 2d 30  01  01 66  01 76 \
             0f 31 37 30 30 30 30 30 30 30 30 30 30 30 2d 35  03  01 7a  01 31  01 61  01 32  01 7a  01 33",
        ),
        ("xf, inline stream flagged free-form", "78 66", "71 02 02  03 37 2d 30  01  01 66  01 31  03 61 62 63  01  01 66  01 32"),
        (
            "z, inline sorted set in score order",
            "7a",
            "51 00 02  80 00 00 00 00 00 00 00  04 7a 65 72 6f  c0 69 00 00 00 00 00 00  03 62 6f 62",
        ),
        ("zn, a score of -0 from older data", "7a 6e", "51 00 01  7f ff ff ff ff ff ff ff  03 6e 65 67"),
    ];

    let found = raw_dump(&path);
    assert_eq!(found.len(), expected.len(), "{:02x?}", found);
    for ((found_key, found_value), (what, key, value)) in found.iter().zip(expected.iter()) {
        assert_eq!(found_key, &hex(key), "{}: the key", what);
        assert_eq!(found_value, &hex(value), "{}: the value", what);
    }

    // What was written is what is read back, by this build, after a reopen
    // with the default thresholds, and reading rewrote nothing.
    {
        let storage = Arc::new(RocksDBStorage::new(&path).unwrap());
        assert_eq!(storage.format(), marker(2, 2));
        let executor = CommandExecutor::new(storage.clone());
        let run = |line: &'static str| {
            let executor = &executor;
            async move { executor.execute(Request::parse(line).unwrap()).await.unwrap() }
        };
        assert_eq!(run("GET s").await, text("hi"));
        assert_eq!(run("GET n").await, text("1"));
        assert_eq!(run("JSON.GET j $").await, text(r#"{"a":[true,null],"b":1}"#));
        for (list, items) in [("LRANGE l 0 -1", &["a", "b"][..]), ("LRANGE L 0 -1", &["z", "a", "b", "c"])] {
            assert_eq!(run(list).await, texts(items), "{}", list);
        }
        assert_eq!(run("SMEMBERS st").await, texts(&["a", "b"]));
        assert_eq!(run("SMEMBERS S").await, texts(&["", "a", "c"]));
        assert_eq!(run("HGETALL h").await, texts(&["name", "John"]));
        assert_eq!(run("HGETALL H").await, texts(&["", "", "age", "30", "name", "John"]));
        assert_eq!(run("ZRANGE z 0 -1 WITHSCORES").await, texts(&["zero", "0", "bob", "200"]));
        assert_eq!(run("ZRANGE zn 0 -1 WITHSCORES").await, texts(&["neg", "-0"]));
        assert_eq!(
            run("ZRANGE Z 0 -1 WITHSCORES").await,
            texts(&["alice", "-1.5", "zero", "0", "bob", "200", "top", "inf"])
        );
        assert_eq!(
            run("XRANGE x - +").await,
            texts(&["1700000000000-0", "f", "v", "1700000000000-5", "z", "1", "a", "2", "z", "3"])
        );
        assert_eq!(
            run("XRANGE X - +").await,
            texts(&[
                "1700000000000-0", "temp", "21", "1700000000000-1", "b", "2", "a", "1", "1700000000001-0", "", "",
                "1700000000001-1", "b", "1", "a", "2", "b", "1",
            ])
        );
        assert_eq!(run("XRANGE xf - +").await, texts(&["abc", "f", "2", "7-0", "f", "1"]));
        assert_eq!(run("EXISTS gone emptied").await, Response::Integer(0));
        let report = storage.check().unwrap().expect("a format-2 database has a consistency checker");
        assert_eq!(report.problems, Vec::<String>::new());
    }
    assert_eq!(raw_dump(&path), found, "reading the database changed it");
}

#[tokio::test]
async fn a_string_with_an_expiry_from_a_later_version_is_readable() {
    // 23.1, second record: never written by this build, must be read.
    let mut db = TestDb::new();
    db.plant("name", &hex("10 01 00 00 01 a3 18 5c 50 00 41 6c 69 63 65"));
    db.clock.set(1_799_999_999_999);
    assert_eq!(db.cmd("GET name").await, text("Alice"));
    assert_eq!(db.cmd("TYPE name").await, text("string"));
    db.clock.set(1_800_000_000_000);
    assert_eq!(db.cmd("GET name").await, Response::Null);
    assert_eq!(db.cmd("TYPE name").await, text("none"));
}

/// The second record of 23.8 holds the ID `abc`. Since stream IDs follow
/// the Redis rule, `XADD` refuses that ID, so the record can only come from
/// older data. `Storage::set` is the way in that exists today.
#[tokio::test]
async fn a_free_form_stream_has_the_golden_bytes_and_the_legacy_behaviour() {
    let mut db = TestDb::new();
    assert_eq!(db.cmd("XADD ev 1700000000000-0 temp 21").await, text("1700000000000-0"));
    assert_eq!(
        error_text(&db.cmd("XADD ev abc temp 22").await),
        "ERR Invalid stream ID specified as stream command argument"
    );

    let entry = |id: &str, value: &str| StreamEntry {
        id: id.to_string(),
        timestamp: UNIX_EPOCH,
        fields: vec![("temp".to_string(), value.to_string())],
    };
    let legacy = DataType::Stream(vec![entry("1700000000000-0", "21"), entry("abc", "22")]);
    db.storage().set("ev", legacy).await.unwrap();
    let golden = hex(
        "71 02 02  0f 31 37 30 30 30 30 30 30 30 30 30 30 30 2d 30  01  04 74 65 6d 70  02 32 31 \
         03 61 62 63  01  04 74 65 6d 70  02 32 32",
    );
    assert_eq!(db.raw("ev"), Some(golden));

    // Entries whose ID is not one come first, and only for `- +`.
    assert_eq!(db.cmd("XLEN ev").await, Response::Integer(2));
    assert_eq!(db.cmd("XRANGE ev - +").await, texts(&["abc", "temp", "22", "1700000000000-0", "temp", "21"]));
    assert_eq!(db.cmd("XRANGE ev 0 +").await, texts(&["1700000000000-0", "temp", "21"]));
    assert_eq!(db.cmd("XRANGE ev - + COUNT 1").await, texts(&["abc", "temp", "22"]));

    // The last ID is the greatest one that parses, wherever it is stored,
    // and the flag stays.
    db.clock.set(5);
    assert_eq!(db.cmd("XADD ev * temp 23").await, text("1700000000000-1"));
    let stored = db.raw("ev").unwrap();
    assert_eq!(&stored[..3], &hex("71 02 03")[..]);
    assert_eq!(
        db.cmd("XRANGE ev - +").await,
        texts(&["abc", "temp", "22", "1700000000000-0", "temp", "21", "1700000000000-1", "temp", "23"])
    );

    // IDs that parse without being canonical sort by value and keep their text.
    let legacy = DataType::Stream(vec![entry("9-0", "a"), entry("007-1", "b"), entry("5", "c"), entry("9-0", "d")]);
    db.storage().set("old", legacy).await.unwrap();
    assert_eq!(db.raw("old").unwrap()[..3], hex("71 02 04")[..]);
    assert_eq!(
        db.cmd("XRANGE old - +").await,
        texts(&["5", "temp", "c", "007-1", "temp", "b", "9-0", "temp", "a", "9-0", "temp", "d"])
    );
    assert_eq!(db.cmd("XRANGE old 6 8").await, texts(&["007-1", "temp", "b"]));
    assert_eq!(
        error_text(&db.cmd("XADD old 9-0 temp e").await),
        "ERR The ID specified in XADD is equal or smaller than the target stream top item"
    );
    assert_eq!(db.cmd("XADD old 9-* temp e").await, text("9-1"));

    // A stream whose IDs are canonical and increasing is not FREEFORM.
    db.storage().set("plain", DataType::Stream(vec![entry("1-0", "a"), entry("1-1", "b")])).await.unwrap();
    assert_eq!(db.raw("plain").unwrap()[..3], hex("71 00 02")[..]);
}

// ---------------------------------------------------------------------------
// Expiry (specification section 16), with hand-built records
// ---------------------------------------------------------------------------

/// A record of each type that expires at 1000 ms, and the name of its type.
fn expiring_records() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    vec![
        ("s", "string", hex("10 01 00 00 00 00 00 00 03 e8  35")),
        ("l", "list", hex("21 01 00 00 00 00 00 00 03 e8  02 01 61 01 62")),
        ("st", "set", hex("31 01 00 00 00 00 00 00 03 e8  02 01 61 01 62")),
        ("h", "hash", hex("41 01 00 00 00 00 00 00 03 e8  01 01 66 01 76")),
        ("z", "zset", hex("51 01 00 00 00 00 00 00 03 e8  01 bf f0 00 00 00 00 00 00 01 6d")),
        ("j", "json", hex("60 01 00 00 00 00 00 00 03 e8  7b 7d")),
        ("x", "stream", hex("71 01 00 00 00 00 00 00 03 e8  01 03 35 2d 30 01 01 66 01 76")),
    ]
}

fn plant_expiring(db: &mut TestDb) {
    db.close();
    {
        let raw = raw_open(&db.path);
        for (name, _, record) in expiring_records() {
            raw.put(name.as_bytes(), record).unwrap();
        }
    }
    db.reopen();
}

/// Every read of every key, whatever type the key holds.
fn all_reads(name: &str) -> Vec<Request> {
    let k = || name.to_string();
    vec![
        Request::Get { key: k() },
        Request::LRange { key: k(), start: 0, stop: -1 },
        Request::LLen { key: k() },
        Request::SMembers { key: k() },
        Request::SIsMember { key: k(), member: key("a") },
        Request::SCard { key: k() },
        Request::HGet { key: k(), field: key("f") },
        Request::HGetAll { key: k() },
        Request::HExists { key: k(), field: key("f") },
        Request::ZRange { key: k(), start: 0, stop: -1, with_scores: true },
        Request::ZScore { key: k(), member: key("m") },
        Request::ZCard { key: k() },
        Request::JsonGet { key: k(), path: key("$") },
        Request::XRange { key: k(), start: key("-"), end: key("+"), count: None },
        Request::XLen { key: k() },
    ]
}

#[tokio::test]
async fn an_expired_value_is_absent_to_every_read() {
    let mut db = TestDb::new();
    plant_expiring(&mut db);

    // One millisecond before the expiry time everything is there.
    db.clock.set(999);
    for (name, type_name, _) in expiring_records() {
        assert_eq!(db.run(Request::Type { key: key(name) }).await, text(type_name));
        assert_eq!(db.run(Request::Exists { keys: vec![key(name)] }).await, Response::Integer(1));
    }
    assert_eq!(db.cmd("GET s").await, text("5"));
    assert_eq!(db.cmd("LRANGE l 0 -1").await, texts(&["a", "b"]));
    assert_eq!(db.cmd("SMEMBERS st").await, texts(&["a", "b"]));
    assert_eq!(db.cmd("HGETALL h").await, texts(&["f", "v"]));
    assert_eq!(db.cmd("ZRANGE z 0 -1 WITHSCORES").await, texts(&["m", "1"]));
    assert_eq!(db.cmd("JSON.GET j $").await, text("{}"));
    assert_eq!(db.cmd("XRANGE x - +").await, texts(&["5-0", "f", "v"]));
    // A live value of another type is still the wrong type.
    assert_eq!(error_text(&db.cmd("GET l").await), WRONGTYPE);

    // At the expiry time the key is gone for every command: a missing key,
    // never the wrong type.
    for now in [1000, 1001, u64::MAX] {
        db.clock.set(now);
        let names: Vec<String> = expiring_records().iter().map(|(name, _, _)| name.to_string()).collect();
        assert_eq!(db.run(Request::Exists { keys: names.clone() }).await, Response::Integer(0));
        for name in &names {
            assert_eq!(db.run(Request::Type { key: name.clone() }).await, text("none"), "TYPE {} at {}", name, now);
            for request in all_reads(name) {
                let reply = db.run(request.clone()).await;
                let missing = match &request {
                    Request::Get { .. } | Request::HGet { .. } | Request::ZScore { .. } | Request::JsonGet { .. } => Response::Null,
                    Request::LRange { .. }
                    | Request::SMembers { .. }
                    | Request::HGetAll { .. }
                    | Request::ZRange { .. }
                    | Request::XRange { .. } => Response::Array(vec![]),
                    _ => Response::Integer(0),
                };
                assert_eq!(reply, missing, "{:?} at {}", request, now);
            }
        }
    }

    // Reads never remove the record: back before the expiry time, it is there.
    db.clock.set(999);
    assert_eq!(db.cmd("GET s").await, text("5"));
    assert_eq!(db.raw("s"), Some(expiring_records()[0].2.clone()));
}

#[tokio::test]
async fn a_write_that_finds_an_expired_value_starts_from_nothing_and_removes_it() {
    let mut db = TestDb::new();

    // Each write command creates a fresh value with no expiry, whatever
    // type the expired value had.
    let creators: [(&str, Response, &str); 9] = [
        ("SET {} v", Response::Ok, "10 00 76"),
        ("INCR {}", Response::Integer(1), "10 00 31"),
        ("APPEND {} ab", Response::Integer(2), "10 00 61 62"),
        ("RPUSH {} a", Response::Integer(1), "21 00 01 01 61"),
        ("SADD {} a", Response::Integer(1), "31 00 01 01 61"),
        ("HSET {} f v", Response::Integer(1), "41 00 01 01 66 01 76"),
        ("ZADD {} 1 m", Response::Integer(1), "51 00 01 bf f0 00 00 00 00 00 00 01 6d"),
        ("JSON.SET {} $ 7", Response::Ok, "60 00 37"),
        ("XADD {} 7-7 f v", text("7-7"), "71 00 01 03 37 2d 37 01 01 66 01 76"),
    ];
    for (command, reply, record) in creators {
        plant_expiring(&mut db);
        db.clock.set(1000);
        for (name, _, _) in expiring_records() {
            assert_eq!(db.cmd(&command.replace("{}", name)).await, reply, "{} on {}", command, name);
        }
        for (name, _, _) in expiring_records() {
            assert_eq!(db.raw(name), Some(hex(record)), "{} on {}", command, name);
        }
    }

    // Commands that only remove find nothing, and take the expired record
    // away while they are there.
    let removers: [(&str, Response); 7] = [
        ("LPOP {}", Response::Null),
        ("RPOP {}", Response::Null),
        ("SREM {} a", Response::Integer(0)),
        ("HDEL {} f", Response::Integer(0)),
        ("ZREM {} m", Response::Integer(0)),
        ("JSON.DEL {} $", Response::Integer(0)),
        ("DEL {}", Response::Integer(0)),
    ];
    for (command, reply) in removers {
        plant_expiring(&mut db);
        db.clock.set(1000);
        for (name, _, _) in expiring_records() {
            assert_eq!(db.cmd(&command.replace("{}", name)).await, reply, "{} on {}", command, name);
        }
        db.clock.set(0);
        for (name, _, _) in expiring_records() {
            assert_eq!(db.raw(name), None, "{} left the expired record of {} behind", command, name);
        }
    }

    // DEL counts only the keys that were alive.
    plant_expiring(&mut db);
    db.clock.set(1000);
    assert_eq!(db.cmd("SET alive 1").await, Response::Ok);
    assert_eq!(db.cmd("DEL s alive l missing").await, Response::Integer(1));
    db.clock.set(0);
    assert_eq!(db.cmd("EXISTS s alive l").await, Response::Integer(0));
    assert_eq!(db.cmd("EXISTS st").await, Response::Integer(1), "keys the DEL did not name are untouched");
}

#[tokio::test]
async fn a_write_to_a_live_value_keeps_its_expiry_and_set_clears_it() {
    let mut db = TestDb::new();
    plant_expiring(&mut db);
    db.clock.set(999);
    let expiry = "00 00 00 00 00 00 03 e8";

    assert_eq!(db.cmd("APPEND s 0").await, Response::Integer(2));
    assert_eq!(db.raw("s"), Some(hex(&format!("10 01 {} 35 30", expiry))));
    assert_eq!(db.cmd("INCR s").await, Response::Integer(51));
    assert_eq!(db.cmd("DECRBY s 60").await, Response::Integer(-9));
    assert_eq!(db.raw("s"), Some(hex(&format!("10 01 {} 2d 39", expiry))));

    assert_eq!(db.cmd("RPUSH l c").await, Response::Integer(3));
    assert_eq!(db.cmd("LPUSH l z").await, Response::Integer(4));
    assert_eq!(db.cmd("LPOP l").await, text("z"));
    assert_eq!(db.cmd("RPOP l").await, text("c"));
    assert_eq!(db.raw("l"), Some(hex(&format!("21 01 {} 02 01 61 01 62", expiry))));

    assert_eq!(db.cmd("SADD st c").await, Response::Integer(1));
    assert_eq!(db.cmd("SREM st a").await, Response::Integer(1));
    assert_eq!(db.raw("st"), Some(hex(&format!("31 01 {} 02 01 62 01 63", expiry))));

    assert_eq!(db.cmd("HSET h g w").await, Response::Integer(1));
    assert_eq!(db.cmd("HDEL h f").await, Response::Integer(1));
    assert_eq!(db.raw("h"), Some(hex(&format!("41 01 {} 01 01 67 01 77", expiry))));

    assert_eq!(db.cmd("ZADD z 2 n").await, Response::Integer(1));
    assert_eq!(db.cmd("ZREM z m").await, Response::Integer(1));
    assert_eq!(db.raw("z"), Some(hex(&format!("51 01 {} 01 c0 00 00 00 00 00 00 00 01 6e", expiry))));

    assert_eq!(db.cmd("JSON.SET j $ [1]").await, Response::Ok);
    assert_eq!(db.raw("j"), Some(hex(&format!("60 01 {} 5b 31 5d", expiry))));

    assert_eq!(db.cmd("XADD x 6-0 g w").await, text("6-0"));
    assert_eq!(db.raw("x"), Some(hex(&format!("71 01 {} 02 03 35 2d 30 01 01 66 01 76 03 36 2d 30 01 01 67 01 77", expiry))));

    // Everything still expires when its time comes.
    db.clock.set(1000);
    assert_eq!(db.cmd("EXISTS s l st h z j x").await, Response::Integer(0));

    // SET writes no expiry, over a string or over any other type.
    db.clock.set(999);
    assert_eq!(db.cmd("SET s plain").await, Response::Ok);
    assert_eq!(db.cmd("SET l plain").await, Response::Ok);
    assert_eq!(db.raw("s"), Some(hex("10 00 70 6c 61 69 6e")));
    assert_eq!(db.raw("l"), Some(hex("10 00 70 6c 61 69 6e")));
    db.clock.set(u64::MAX);
    assert_eq!(db.cmd("GET s").await, text("plain"));

    // A collection emptied by its last removal is deleted, expiry and all.
    db.clock.set(999);
    assert_eq!(db.cmd("HDEL h g").await, Response::Integer(1));
    assert_eq!(db.raw("h"), None);
}

#[tokio::test]
async fn the_storage_methods_honour_expiry_with_the_system_clock() {
    let mut db = TestDb::new();
    // Long past, and far in the future, by the system's clock.
    db.plant("gone", &hex("10 01 00 00 00 00 00 00 00 01  41"));
    db.plant("here", &hex("10 01 ff ff ff ff ff ff ff ff  41"));
    let storage = db.storage().clone();
    assert_eq!(storage.get("gone").await.unwrap(), None);
    assert!(!storage.exists("gone").await.unwrap());
    assert_eq!(storage.get_type("gone").await.unwrap(), None);
    assert_eq!(storage.get("here").await.unwrap(), Some(DataType::String("A".to_string())));
    assert!(storage.exists("here").await.unwrap());
    assert_eq!(storage.get_type("here").await.unwrap(), Some("string".to_string()));
    assert_eq!(storage.exists_multiple(&[key("gone"), key("here"), key("here")]).await.unwrap(), 2);
    // Deleting an expired key reports that nothing was there, and removes it.
    assert!(!storage.delete("gone").await.unwrap());
    assert!(storage.delete("here").await.unwrap());
    drop(storage);
    assert_eq!(db.raw("gone"), None);
    assert_eq!(db.raw("here"), None);
}

// ---------------------------------------------------------------------------
// Records this build cannot use
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_record_that_does_not_decode_is_reported_with_its_key() {
    let mut db = TestDb::new();
    let cases: [(&str, &str, &str); 9] = [
        ("empty", "", "GET {}"),
        ("unknown kind", "ff 00 61", "GET {}"),
        ("format-1 bincode", "00 00 00 00 02 00 00 00 00 00 00 00 68 69", "GET {}"),
        ("unknown flag", "10 04 61", "GET {}"),
        ("unsorted set", "31 00 02 01 62 01 61", "SMEMBERS {}"),
        ("trailing bytes", "21 00 01 01 61 00", "LLEN {}"),
        ("truncated hash", "41 00 02 01 61 01 62", "HGET {} a"),
        ("NaN score", "51 00 01 ff f8 00 00 00 00 00 00 01 61", "ZCARD {}"),
        ("text that is not UTF-8", "10 00 ff fe", "GET {}"),
    ];
    for (name, record, command) in cases {
        let key = format!("bad {}", name);
        db.plant(&key, &hex(record));
        let reply = db.run(match command {
            "GET {}" => Request::Get { key: key.clone() },
            "SMEMBERS {}" => Request::SMembers { key: key.clone() },
            "LLEN {}" => Request::LLen { key: key.clone() },
            "HGET {} a" => Request::HGet { key: key.clone(), field: "a".to_string() },
            _ => Request::ZCard { key: key.clone() },
        })
        .await;
        let message = error_text(&reply);
        assert!(message.contains("Corrupt or unsupported record for key"), "{}: {}", name, message);
        assert!(message.contains(&format!("{:?}", key)), "{}: the error must name the key: {}", name, message);
        // A write command does not paper over it either.
        let reply = db.run(Request::LPush { key: key.clone(), values: vec!["x".to_string()] }).await;
        assert!(matches!(reply, Response::Error(_)), "{}: LPUSH replied {:?}", name, reply);
        assert_eq!(db.raw(&key), Some(hex(record)), "{}: the record was changed", name);
    }
}

// ---------------------------------------------------------------------------
// Opening: both formats in one build
// ---------------------------------------------------------------------------

fn string(value: &str) -> DataType {
    DataType::String(value.to_string())
}

#[tokio::test]
async fn this_build_opens_a_format_1_and_a_format_2_database() {
    let dir = TempDir::new().unwrap();
    let (one, two) = (dir.path().join("one"), dir.path().join("two"));

    // A new database is format 2 unless format 1 is asked for.
    assert_eq!(StorageOptions::default().new_database_format, 2);
    assert_eq!(diskdb::Config::default().storage_format, 2);
    let format1_options = StorageOptions { new_database_format: 1, ..StorageOptions::default() };
    {
        let storage = RocksDBStorage::with_options(&one, &format1_options).unwrap();
        assert_eq!(storage.format(), marker(1, 1));
        assert!(storage.command_engine().is_none(), "format 1 runs on the executor's built-in code");
        storage.set("k", string("v")).await.unwrap();
    }
    {
        let storage = RocksDBStorage::new(&two).unwrap();
        assert_eq!(storage.format(), marker(2, 2));
        assert!(storage.command_engine().is_some());
        storage.set("k", string("v")).await.unwrap();
    }
    // The same value, in two layouts.
    let bincode_bytes = bincode::serialize(&string("v")).unwrap();
    assert_eq!(raw_open(&one).get(b"k").unwrap(), Some(bincode_bytes.clone()));
    assert_eq!(raw_open(&two).get(b"k").unwrap(), Some(hex("10 00 76")));

    // An existing database opens in its own format, whatever is asked for
    // new ones and when nothing is asked for, and neither its marker nor
    // its data is rewritten: a format-1 database is not converted by being
    // opened with a build whose new databases are format 2.
    for _ in 0..2 {
        for options in [StorageOptions::default(), format2_options(), format1_options.clone()] {
            let asked_for = options.new_database_format;
            let storage = RocksDBStorage::with_options(&one, &options).unwrap();
            assert_eq!(storage.format(), marker(1, 1), "asked for {}", asked_for);
            assert!(storage.command_engine().is_none(), "asked for {}", asked_for);
            assert_eq!(storage.get("k").await.unwrap(), Some(string("v")), "asked for {}", asked_for);
            // Written to, it stays format 1 as well.
            storage.set("again", string("w")).await.unwrap();
            drop(storage);
            assert_eq!(raw_open(&one).get(b"again").unwrap(), Some(bincode::serialize(&string("w")).unwrap()));

            let storage = RocksDBStorage::with_options(&two, &options).unwrap();
            assert_eq!(storage.format(), marker(2, 2), "asked for {}", asked_for);
            assert!(storage.command_engine().is_some(), "asked for {}", asked_for);
            assert_eq!(storage.get("k").await.unwrap(), Some(string("v")), "asked for {}", asked_for);
            storage.set("again", string("w")).await.unwrap();
            drop(storage);
            assert_eq!(raw_open(&two).get(b"again").unwrap(), Some(hex("10 00 77")));
        }
    }
    {
        let storage = Database::open(&one).unwrap();
        assert_eq!(storage.format(), marker(1, 1), "the embedded API with its default options");
    }
    assert_eq!(raw_open(&one).get(FORMAT_MARKER_KEY).unwrap(), Some(marker(1, 1).encode().to_vec()));
    assert_eq!(raw_open(&one).get(b"k").unwrap(), Some(bincode_bytes));
    assert_eq!(raw_open(&two).get(FORMAT_MARKER_KEY).unwrap(), Some(marker(2, 2).encode().to_vec()));
    assert_eq!(raw_open(&two).get(b"k").unwrap(), Some(hex("10 00 76")));
}

#[tokio::test]
async fn an_unmarked_database_with_data_is_format_1_whatever_is_asked_for() {
    let bytes = bincode::serialize(&string("data")).unwrap();
    for options in [StorageOptions::default(), format2_options(), StorageOptions { new_database_format: 1, ..format2_options() }] {
        let dir = TempDir::new().unwrap();
        raw_open(dir.path()).put(b"old", &bytes).unwrap();
        let storage = RocksDBStorage::with_options(dir.path(), &options).unwrap();
        assert_eq!(storage.format(), marker(1, 1), "asked for {}", options.new_database_format);
        assert!(storage.command_engine().is_none());
        assert_eq!(storage.get("old").await.unwrap(), Some(string("data")));
        drop(storage);
        assert_eq!(raw_open(dir.path()).get(FORMAT_MARKER_KEY).unwrap(), Some(marker(1, 1).encode().to_vec()));
        assert_eq!(raw_open(dir.path()).get(b"old").unwrap(), Some(bytes.clone()), "the data was rewritten");
    }
}

#[test]
fn a_new_database_format_other_than_1_or_2_is_refused() {
    for format in [0, 3, u32::MAX] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let options = StorageOptions { new_database_format: format, ..StorageOptions::default() };
        match RocksDBStorage::with_options(&path, &options) {
            Ok(_) => panic!("format {} was accepted", format),
            Err(e) => {
                assert!(matches!(e, DiskDBError::Config(_)), "{:?}", e);
                assert!(e.to_string().contains("expected 1 or 2"), "{}", e);
            }
        }
        assert!(!path.exists(), "nothing may be created for a refused option");
    }
}

/// The engine is chosen by the marker's minimum reader version: that is the
/// number that says how the data is laid out.
#[tokio::test]
async fn the_engine_follows_the_minimum_reader_version() {
    // Format-2 data marked by a later, additive version (3, 2).
    let dir = TempDir::new().unwrap();
    {
        let storage = RocksDBStorage::with_options(dir.path(), &format2_options()).unwrap();
        storage.set("k", string("v")).await.unwrap();
    }
    raw_open(dir.path()).put(FORMAT_MARKER_KEY, marker(3, 2).encode()).unwrap();
    for opened in 0..2 {
        let storage = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
        assert_eq!(storage.format(), marker(3, 2));
        assert!(storage.command_engine().is_some());
        let executor = CommandExecutor::new(storage.clone());
        assert_eq!(executor.execute(Request::Type { key: key("k") }).await.unwrap(), text("string"));
        assert_eq!(
            executor.execute(Request::Append { key: key("k"), value: key("!") }).await.unwrap(),
            Response::Integer(2 + opened)
        );
    }
    assert_eq!(raw_open(dir.path()).get(b"k").unwrap(), Some(hex("10 00 76 21 21")));
    assert_eq!(raw_open(dir.path()).get(FORMAT_MARKER_KEY).unwrap(), Some(marker(3, 2).encode().to_vec()));

    // Format-1 data marked (2, 1): a format-1 reader may use it, so it is
    // format-1 data and stays bincode.
    let dir = TempDir::new().unwrap();
    {
        let raw = raw_open(dir.path());
        raw.put(b"k", bincode::serialize(&string("v")).unwrap()).unwrap();
        raw.put(FORMAT_MARKER_KEY, marker(2, 1).encode()).unwrap();
    }
    {
        let storage = Arc::new(RocksDBStorage::with_options(dir.path(), &format2_options()).unwrap());
        assert_eq!(storage.format(), marker(2, 1));
        assert!(storage.command_engine().is_none());
        let executor = CommandExecutor::new(storage.clone());
        assert_eq!(executor.execute(Request::Append { key: key("k"), value: key("!") }).await.unwrap(), Response::Integer(2));
    }
    assert_eq!(raw_open(dir.path()).get(b"k").unwrap(), Some(bincode::serialize(&string("v!")).unwrap()));

    // A reader version above what this build supports is refused.
    let dir = TempDir::new().unwrap();
    raw_open(dir.path()).put(FORMAT_MARKER_KEY, marker(4, 4).encode()).unwrap();
    let message = RocksDBStorage::new(dir.path()).err().expect("refused").to_string();
    assert!(message.contains("supports format version 3"), "{}", message);
}

// ---------------------------------------------------------------------------
// A format-2 database behind the usual interfaces
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_storage_methods_read_and_write_whole_values() {
    let mut db = TestDb::new();
    let storage = db.storage().clone();
    let entry = |id: &str, fields: &[(&str, &str)]| StreamEntry {
        id: id.to_string(),
        timestamp: UNIX_EPOCH + Duration::from_millis(id.split('-').next().unwrap().parse().unwrap()),
        fields: fields.iter().map(|(field, value)| (field.to_string(), value.to_string())).collect(),
    };
    let values: Vec<(&str, DataType, &str)> = vec![
        ("s", string("héllo"), "string"),
        ("empty", string(""), "string"),
        ("l", DataType::List(vec![key("b"), key(""), key("a"), key("b")]), "list"),
        ("st", DataType::Set(HashSet::from([key("b"), key("a"), key("")])), "set"),
        ("h", DataType::Hash(HashMap::from([(key("f"), key("v")), (key(""), key("")), (key("a"), key("z"))])), "hash"),
        (
            "z",
            DataType::SortedSet(BTreeMap::from([
                (key("a"), 2.0),
                (key("b"), -0.0),
                (key("c"), 0.0),
                (key("d"), f64::NEG_INFINITY),
                (key("e"), f64::INFINITY),
            ])),
            "zset",
        ),
        ("j", DataType::Json(serde_json::json!({"b": [1, 2.5, null], "a": "x"})), "json"),
        ("x", DataType::Stream(vec![entry("5-0", &[("f", "v"), ("a", "b")]), entry("5-1", &[])]), "stream"),
        // Empty collections cannot be made by commands but can be stored.
        ("el", DataType::List(vec![]), "list"),
        ("est", DataType::Set(HashSet::new()), "set"),
        ("eh", DataType::Hash(HashMap::new()), "hash"),
        ("ez", DataType::SortedSet(BTreeMap::new()), "zset"),
        ("ex", DataType::Stream(vec![]), "stream"),
    ];
    for (name, value, type_name) in &values {
        storage.set(name, value.clone()).await.unwrap();
        assert_eq!(storage.get(name).await.unwrap().as_ref(), Some(value), "{}", name);
        assert_eq!(storage.get_type(name).await.unwrap().as_deref(), Some(*type_name));
        assert!(storage.exists(name).await.unwrap());
    }
    // Commands see what the storage methods wrote, in the defined orders.
    assert_eq!(db.cmd("LRANGE l 0 -1").await, texts(&["b", "", "a", "b"]));
    assert_eq!(db.cmd("SMEMBERS st").await, texts(&["", "a", "b"]));
    assert_eq!(db.cmd("HGETALL h").await, texts(&["", "", "a", "z", "f", "v"]));
    assert_eq!(db.cmd("ZRANGE z 0 -1 WITHSCORES").await, texts(&["d", "-inf", "b", "-0", "c", "0", "a", "2", "e", "inf"]));
    assert_eq!(db.cmd("JSON.GET j $").await, text(r#"{"a":"x","b":[1,2.5,null]}"#));
    assert_eq!(db.cmd("XRANGE x - +").await, texts(&["5-0", "f", "v", "a", "b", "5-1"]));
    assert_eq!(db.cmd("TYPE el").await, text("list"));
    assert_eq!(db.cmd("EXISTS el est eh ez ex").await, Response::Integer(5));
    assert_eq!(db.cmd("LLEN el").await, Response::Integer(0));
    assert_eq!(db.cmd("LPOP el").await, Response::Null);
    assert_eq!(db.cmd("TYPE el").await, text("list"), "popping from an empty list leaves it, as in format 1");
    assert_eq!(db.cmd("SREM est a").await, Response::Integer(0));
    assert_eq!(db.cmd("TYPE est").await, text("none"), "removing from an empty set deletes it, as in format 1");

    // And the other way round.
    assert_eq!(db.cmd("RPUSH made a b").await, Response::Integer(2));
    assert_eq!(storage.get("made").await.unwrap(), Some(DataType::List(vec![key("a"), key("b")])));
    assert_eq!(storage.get_or_create_list("made").await.unwrap(), DataType::List(vec![key("a"), key("b")]));
    assert!(matches!(storage.get_or_create_set("made").await, Err(DiskDBError::Command(message)) if message == WRONGTYPE));
    assert_eq!(storage.get_string("s").await.unwrap().as_deref(), Some("héllo"));

    // Replacing a value of another type, deleting, counting.
    storage.set("l", string("now a string")).await.unwrap();
    assert_eq!(db.cmd("GET l").await, text("now a string"));
    assert!(storage.delete("l").await.unwrap());
    assert!(!storage.delete("l").await.unwrap());
    assert_eq!(storage.get("l").await.unwrap(), None);
    assert_eq!(storage.get_type("l").await.unwrap(), None);
    assert_eq!(storage.exists_multiple(&[key("s"), key("l"), key("s")]).await.unwrap(), 2);
    assert_eq!(storage.delete_multiple(&[key("s"), key("l"), key("st")]).await.unwrap(), 2);

    // Reserved keys are refused by every method, and a multi-key call that
    // names one does nothing.
    let reserved = |result: diskdb::Result<()>| {
        matches!(result, Err(DiskDBError::Command(message)) if message.contains("reserved for internal use"))
    };
    for name in ["\0", "\0diskdb\0format", "\0x"] {
        assert!(reserved(storage.get(name).await.map(|_| ())), "get {:?}", name);
        assert!(reserved(storage.set(name, string("x")).await), "set {:?}", name);
        assert!(reserved(storage.delete(name).await.map(|_| ())), "delete {:?}", name);
        assert!(reserved(storage.exists(name).await.map(|_| ())), "exists {:?}", name);
        assert!(reserved(storage.get_type(name).await.map(|_| ())), "get_type {:?}", name);
        assert!(reserved(storage.delete_multiple(&[key("h"), key(name)]).await.map(|_| ())), "delete_multiple {:?}", name);
        assert!(reserved(storage.exists_multiple(&[key("h"), key(name)]).await.map(|_| ())), "exists_multiple {:?}", name);
    }
    assert!(storage.exists("h").await.unwrap());
    // A NaN score has no encoding.
    let nan = DataType::SortedSet(BTreeMap::from([(key("m"), f64::NAN)]));
    assert!(storage.set("nan", nan).await.unwrap_err().to_string().contains("NaN"));
    assert!(!storage.exists("nan").await.unwrap());

    drop(storage);
    db.reopen();
    assert_eq!(db.storage().get("h").await.unwrap(), Some(values[4].1.clone()), "values survive a reopen");
    assert_eq!(db.raw("\0diskdb\0format"), Some(marker(2, 2).encode().to_vec()));
}

/// Requests the differential generator does not produce (commands with no
/// values, which only a `Request` built directly can carry, and number and
/// JSON spellings outside its pools) get the same reply from both formats.
#[tokio::test]
async fn hand_picked_requests_get_the_same_replies_in_both_formats() {
    let dir = TempDir::new().unwrap();
    let format1_options = StorageOptions { new_database_format: 1, ..format2_options() };
    let one = Arc::new(RocksDBStorage::with_options(dir.path().join("one"), &format1_options).unwrap());
    let two = Arc::new(RocksDBStorage::with_options(dir.path().join("two"), &format2_options()).unwrap());
    assert!(one.command_engine().is_none() && two.command_engine().is_some());
    let clock = Arc::new(ManualClock::new(1_000));
    let executors = [CommandExecutor::with_clock(one, clock.clone()), CommandExecutor::with_clock(two, clock.clone())];

    let k = |name: &str| name.to_string();
    let none = Vec::<String>::new;
    let mut requests = vec![
        // No values at all.
        Request::LPush { key: k("l"), values: none() },
        Request::Type { key: k("l") },
        Request::LLen { key: k("l") },
        Request::LPop { key: k("l"), count: None },
        Request::RPop { key: k("l"), count: None },
        Request::LRange { key: k("l"), start: 0, stop: -1 },
        Request::Type { key: k("l") },
        Request::RPush { key: k("l"), values: none() },
        Request::RPush { key: k("l"), values: vec![k("a")] },
        Request::LPush { key: k("l"), values: none() },
        Request::LRange { key: k("l"), start: 0, stop: -1 },
        Request::SAdd { key: k("s"), members: none() },
        Request::Type { key: k("s") },
        Request::SCard { key: k("s") },
        Request::SMembers { key: k("s") },
        Request::SIsMember { key: k("s"), member: k("") },
        Request::SRem { key: k("s"), members: none() },
        Request::Type { key: k("s") },
        Request::SRem { key: k("s"), members: none() },
        Request::ZAdd { key: k("z"), members: Vec::new() },
        Request::Type { key: k("z") },
        Request::ZCard { key: k("z") },
        Request::ZRange { key: k("z"), start: 0, stop: -1, with_scores: true },
        Request::ZRem { key: k("z"), members: none() },
        Request::Type { key: k("z") },
        Request::HDel { key: k("h"), fields: none() },
        Request::HSet { key: k("h"), field: k(""), value: k("") },
        Request::HDel { key: k("h"), fields: none() },
        Request::HGetAll { key: k("h") },
        Request::Del { keys: none() },
        Request::Exists { keys: none() },
        Request::Exists { keys: vec![k("h"), k("h"), k("nope"), k("h")] },
        Request::Del { keys: vec![k("h"), k("h"), k("nope")] },
        // A stream entry with no fields, and one field named twice.
        Request::XAdd { key: k("x"), id: k("*"), fields: Vec::new() },
        Request::XAdd { key: k("x"), id: k("*"), fields: vec![(k("f"), k("1")), (k("f"), k("2"))] },
        Request::XAdd { key: k("x"), id: k("1000-*"), fields: vec![(k(""), k(""))] },
        Request::XRange { key: k("x"), start: k("-"), end: k("+"), count: None },
        Request::XRange { key: k("x"), start: k("1000-1"), end: k("1000"), count: Some(5) },
        Request::XRange { key: k("x"), start: k("+"), end: k("-"), count: None },
        Request::XLen { key: k("x") },
        // One member named several times in one ZADD; both zeros.
        Request::ZAdd { key: k("z"), members: vec![(1.0, k("a")), (2.0, k("a")), (0.0, k("p")), (-0.0, k("n")), (2.0, k(""))] },
        Request::ZRange { key: k("z"), start: 0, stop: -1, with_scores: true },
        Request::ZAdd { key: k("z"), members: vec![(2.0, k("a"))] },
        Request::ZAdd { key: k("z"), members: vec![(-0.0, k("p")), (0.0, k("n")), (5e-324, k("tiny")), (f64::MAX, k("max"))] },
        Request::ZRange { key: k("z"), start: -100, stop: 100, with_scores: true },
        Request::ZScore { key: k("z"), member: k("tiny") },
        Request::ZScore { key: k("z"), member: k("max") },
        Request::ZRange { key: k("z"), start: i64::MIN, stop: i64::MAX, with_scores: false },
        Request::ZRange { key: k("z"), start: i64::MAX, stop: i64::MIN, with_scores: false },
        Request::LRange { key: k("l"), start: i64::MIN, stop: i64::MAX },
        // Appending nothing to nothing.
        Request::Append { key: k("e"), value: k("") },
        Request::Get { key: k("e") },
        Request::Type { key: k("e") },
        Request::IncrBy { key: k("fresh"), delta: i64::MIN },
        Request::Get { key: k("fresh") },
        Request::DecrBy { key: k("fresh"), delta: i64::MIN },
        Request::DecrBy { key: k("fresh"), delta: 1 },
    ];
    // Spellings of integers.
    for spelling in ["+5", "05", " 5", "5 ", "", "-0", "0x10", "9223372036854775807", "-9223372036854775808", "9223372036854775808", "١"] {
        requests.push(Request::Set { key: k("n"), value: k(spelling) });
        requests.push(Request::Incr { key: k("n") });
        requests.push(Request::Get { key: k("n") });
        requests.push(Request::Decr { key: k("n") });
        requests.push(Request::Decr { key: k("n") });
        requests.push(Request::Get { key: k("n") });
    }
    // Spellings of JSON.
    for json in [
        "1.0", "1e2", "-0", "-0.0", "1E400", "18446744073709551616", "-9223372036854775809", "1.7976931348623157e308",
        "0.1e-7", "123456789012345678901234567890", "5e-324", " [1 , 2] ", r#"{"b":1,"a":2,"a":3}"#, r#""\u00e9\n""#,
        r#""é""#, "null", "true", "[]", "{}", r#"{"":{"":[]}}"#, "[[[[[[1]]]]]]", "1 ", "\t1", "01", "+1", ".5", "NaN",
    ] {
        requests.push(Request::JsonSet { key: k("j"), path: k("$"), value: k(json) });
        requests.push(Request::JsonGet { key: k("j"), path: k(".") });
        requests.push(Request::JsonGet { key: k("j"), path: k("$.a") });
        requests.push(Request::Type { key: k("j") });
    }
    requests.push(Request::JsonSet { key: k("j"), path: k("$.a"), value: k("1") });
    requests.push(Request::JsonSet { key: k("l"), path: k("$.a"), value: k("1") });
    requests.push(Request::JsonSet { key: k("l"), path: k("$"), value: k("{") });
    requests.push(Request::JsonSet { key: k("\0x"), path: k("$"), value: k("{") });
    requests.push(Request::JsonDel { key: k("j"), path: k("$.a") });
    requests.push(Request::JsonDel { key: k("l"), path: k(".") });
    requests.push(Request::JsonDel { key: k("j"), path: k(".") });
    requests.push(Request::JsonDel { key: k("j"), path: k(".") });

    for (index, request) in requests.into_iter().enumerate() {
        let mut replies = Vec::new();
        for executor in &executors {
            replies.push(match executor.execute(request.clone()).await {
                Ok(Response::String(None)) => Response::Null,
                Ok(reply) => reply,
                Err(e) => Response::Error(e.to_string()),
            });
        }
        assert_eq!(replies[0], replies[1], "request {}: {:?} (format 1 on the left, format 2 on the right)", index, request);
    }
}

/// The embedded API on a format-2 database: the operations of
/// `tests/embedded_test.rs`, with the format asked for at open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_embedded_api_works_on_a_format_2_database() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let backups = dir.path().join("backups");
    let options = StorageOptions { new_database_format: 2, backup_dir: Some(backups.clone()), ..StorageOptions::default() };
    let db = Database::open_with_options(&path, &options).unwrap();
    assert_eq!(db.format(), marker(2, 2));

    // Strings and counters.
    db.set("greeting", "hello").await.unwrap();
    assert_eq!(db.get("greeting").await.unwrap().as_deref(), Some("hello"));
    assert_eq!(db.get("missing").await.unwrap(), None);
    assert_eq!(db.incr("visits").await.unwrap(), 1);
    assert_eq!(db.incr_by("visits", 41).await.unwrap(), 42);
    assert_eq!(db.incr_by("visits", -50).await.unwrap(), -8);
    assert_eq!(db.append("greeting", ", world").await.unwrap(), 12);
    assert_eq!(db.get("greeting").await.unwrap().as_deref(), Some("hello, world"));
    // Values no line of the text protocol could carry.
    let awkward = "two  spaces\r\nand a \0 NUL, ünïcödé";
    db.set("", awkward).await.unwrap();
    assert_eq!(db.get("").await.unwrap().as_deref(), Some(awkward));
    db.set("empty", "").await.unwrap();
    assert_eq!(db.get("empty").await.unwrap().as_deref(), Some(""));

    // Keys.
    assert!(db.exists("greeting").await.unwrap());
    assert_eq!(db.key_type("greeting").await.unwrap().as_deref(), Some("string"));
    assert_eq!(db.key_type("missing").await.unwrap(), None);
    assert!(db.del("empty").await.unwrap());
    assert!(!db.del("empty").await.unwrap());

    // Lists.
    assert_eq!(db.rpush("queue", &["a", "b", "c"]).await.unwrap(), 3);
    assert_eq!(db.lpush("queue", &["y", "z"]).await.unwrap(), 5);
    assert_eq!(db.lrange("queue", 0, -1).await.unwrap(), ["z", "y", "a", "b", "c"]);
    assert_eq!(db.lrange("queue", 1, 2).await.unwrap(), ["y", "a"]);
    assert_eq!(db.lpop("queue").await.unwrap().as_deref(), Some("z"));
    assert_eq!(db.rpop("queue").await.unwrap().as_deref(), Some("c"));
    assert_eq!(db.lpop("missing").await.unwrap(), None);

    // Sets.
    assert_eq!(db.sadd("tags", &["rust", "db", "rust"]).await.unwrap(), 2);
    assert_eq!(db.smembers("tags").await.unwrap(), ["db", "rust"], "format 2 returns members in ascending order");
    assert!(db.sismember("tags", "db").await.unwrap());
    assert!(!db.sismember("tags", "nope").await.unwrap());

    // Hashes.
    assert!(db.hset("user", "name", "Ada").await.unwrap());
    assert!(!db.hset("user", "name", "Grace").await.unwrap());
    assert!(db.hset("user", "", "empty field").await.unwrap());
    assert_eq!(db.hget("user", "name").await.unwrap().as_deref(), Some("Grace"));
    assert_eq!(db.hget("user", "age").await.unwrap(), None);
    assert_eq!(
        db.hgetall("user").await.unwrap(),
        HashMap::from([(key("name"), key("Grace")), (key(""), key("empty field"))])
    );

    // Sorted sets.
    assert!(db.zadd("board", 200.0, "bob").await.unwrap());
    assert!(db.zadd("board", 100.0, "alice").await.unwrap());
    assert!(!db.zadd("board", 50.0, "bob").await.unwrap());
    assert_eq!(db.zscore("board", "bob").await.unwrap(), Some(50.0));
    assert_eq!(db.zscore("board", "carol").await.unwrap(), None);
    assert_eq!(db.zrange("board", 0, -1).await.unwrap(), ["bob", "alice"]);
    assert!(db.zadd("board", f64::NAN, "nan").await.is_err());

    // Any command, as text or as a request.
    assert_eq!(db.execute_str("XADD log 5-1 level info").await.unwrap(), text("5-1"));
    assert_eq!(db.execute_str("XLEN log").await.unwrap(), Response::Integer(1));
    assert_eq!(db.execute_str(r#"JSON.SET doc $ {"n":1}"#).await.unwrap(), Response::Ok);
    assert_eq!(db.execute_str("JSON.GET doc $").await.unwrap(), text(r#"{"n":1}"#));
    assert_eq!(db.execute(Request::Ping).await.unwrap(), text("PONG"));
    match db.execute(Request::Info).await.unwrap() {
        Response::String(Some(info)) => {
            assert!(info.starts_with("# Server\r\n"), "{}", info);
            assert!(info.contains("\r\nstorage_format:2\r\n"), "{}", info);
        }
        other => panic!("INFO replied {:?}", other),
    }
    assert_eq!(
        db.execute(Request::Exists { keys: vec![key("greeting"), key("greeting"), key("nope")] }).await.unwrap(),
        Response::Integer(2)
    );

    // Errors are `Err`, with the texts of format 1.
    assert!(matches!(db.lpush("greeting", &["x"]).await, Err(DiskDBError::Command(message)) if message == WRONGTYPE));
    assert!(matches!(db.get("queue").await, Err(DiskDBError::Command(message)) if message == WRONGTYPE));
    assert!(matches!(db.incr("greeting").await, Err(DiskDBError::Command(message)) if message == "Value is not an integer"));
    assert!(matches!(db.get("\0reserved").await, Err(DiskDBError::Command(message)) if message.contains("reserved for internal use")));
    assert!(matches!(db.execute(Request::FlushDb).await, Err(DiskDBError::Command(message)) if message == "FLUSHDB not implemented for safety"));
    db.set("big", "9223372036854775807").await.unwrap();
    assert!(matches!(db.incr("big").await, Err(DiskDBError::Command(message)) if message == "Increment or decrement would overflow"));

    // Concurrent updates to one key are not lost: the engine runs under the
    // executor's key locks.
    let mut tasks = Vec::new();
    for task in 0..8 {
        let db = db.clone();
        tasks.push(tokio::spawn(async move {
            for i in 0..150 {
                db.incr("shared:counter").await.unwrap();
                db.rpush("shared:list", &[&format!("{}-{}", task, i)]).await.unwrap();
                db.hset("shared:hash", &format!("{}-{}", task, i), "x").await.unwrap();
                db.sadd("shared:set", &[&format!("{}-{}", task, i)]).await.unwrap();
                db.zadd("shared:zset", i as f64, &format!("{}-{}", task, i)).await.unwrap();
                db.append("shared:string", "x").await.unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(db.get("shared:counter").await.unwrap().as_deref(), Some("1200"));
    assert_eq!(db.lrange("shared:list", 0, -1).await.unwrap().len(), 1200);
    assert_eq!(db.hgetall("shared:hash").await.unwrap().len(), 1200);
    assert_eq!(db.smembers("shared:set").await.unwrap().len(), 1200);
    assert_eq!(db.zrange("shared:zset", 0, -1).await.unwrap().len(), 1200);
    assert_eq!(db.get("shared:string").await.unwrap().map(|value| value.len()), Some(1200));

    // BACKUP: a checkpoint that opens as a format-2 database of its own.
    let backup_path = db.backup(Some("snap")).await.unwrap();
    assert_eq!(Path::new(&backup_path), backups.join("snap"));
    assert!(db.backup(Some("snap")).await.unwrap_err().to_string().contains("already exists"));
    assert!(db.backup(Some("../escape")).await.unwrap_err().to_string().contains("Invalid backup name"));
    assert!(matches!(db.execute(Request::Backup { name: Some(key("snap2")) }).await.unwrap(), Response::String(Some(path)) if Path::new(&path).is_dir()));
    db.set("after", "the backup").await.unwrap();
    {
        let backup = Database::open(&backup_path).unwrap();
        assert_eq!(backup.format(), marker(2, 2));
        assert_eq!(backup.get("greeting").await.unwrap().as_deref(), Some("hello, world"));
        assert_eq!(backup.lrange("queue", 0, -1).await.unwrap(), ["y", "a", "b"]);
        assert_eq!(backup.get("after").await.unwrap(), None);
    }

    // FLUSH, close, reopen with the default options: still format 2.
    db.flush().await.unwrap();
    let storage = db.storage();
    assert!(storage.command_engine().is_some());
    drop(storage);
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.format(), marker(2, 2));
    assert_eq!(db.get("greeting").await.unwrap().as_deref(), Some("hello, world"));
    assert_eq!(db.get("").await.unwrap().as_deref(), Some(awkward));
    assert_eq!(db.lrange("queue", 0, -1).await.unwrap(), ["y", "a", "b"]);
    assert_eq!(db.smembers("tags").await.unwrap(), ["db", "rust"]);
    assert_eq!(db.zrange("board", 0, -1).await.unwrap(), ["bob", "alice"]);
    assert_eq!(db.get("after").await.unwrap().as_deref(), Some("the backup"));
    assert_eq!(db.execute_str("XRANGE log - +").await.unwrap(), texts(&["5-1", "level", "info"]));
    // A second handle on the same directory is refused, as for format 1.
    assert!(Database::open(&path).is_err());
}

/// Format-2 writes go through the storage's write path, so each sync mode
/// applies to them.
#[tokio::test]
async fn writes_follow_the_sync_mode() {
    // everysec: a command's write marks the log dirty and the flusher syncs it.
    let dir = TempDir::new().unwrap();
    let options = StorageOptions {
        new_database_format: 2,
        sync_mode: SyncMode::EverySec,
        sync_interval: Duration::from_millis(10),
        ..StorageOptions::default()
    };
    let storage = Arc::new(RocksDBStorage::with_options(dir.path(), &options).unwrap());
    let probe = storage.wal_flusher_probe();
    let executor = CommandExecutor::new(storage.clone());
    assert!(probe.is_running());
    // A read is not a write.
    executor.execute(Request::Get { key: key("k") }).await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(probe.sync_count(), 0);
    for request in [
        Request::Set { key: key("k"), value: key("v") },
        Request::RPush { key: key("l"), values: vec![key("a")] },
        Request::Del { keys: vec![key("k")] },
    ] {
        let before = probe.sync_count();
        executor.execute(request.clone()).await.unwrap();
        let started = Instant::now();
        while probe.sync_count() == before {
            assert!(started.elapsed() < DEADLINE, "no WAL sync after {:?}", request);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    drop(executor);
    drop(storage);
    assert!(!probe.is_running());

    // Every mode: what was written is there after a reopen.
    for mode in [SyncMode::Always, SyncMode::EverySec, SyncMode::No] {
        let dir = TempDir::new().unwrap();
        let options = StorageOptions { new_database_format: 2, sync_mode: mode, ..StorageOptions::default() };
        {
            let storage = Arc::new(RocksDBStorage::with_options(dir.path(), &options).unwrap());
            assert_eq!(storage.sync_mode(), mode);
            let executor = CommandExecutor::new(storage.clone());
            for i in 0..20 {
                executor.execute(Request::HSet { key: key("h"), field: format!("f{:02}", i), value: key("v") }).await.unwrap();
            }
            storage.set("whole", string("value")).await.unwrap();
        }
        let storage = Arc::new(RocksDBStorage::with_options(dir.path(), &options).unwrap());
        let executor = CommandExecutor::new(storage.clone());
        assert_eq!(executor.execute(Request::HExists { key: key("h"), field: key("f19") }).await.unwrap(), Response::Integer(1), "{}", mode);
        assert_eq!(storage.get("whole").await.unwrap(), Some(string("value")), "{}", mode);
    }
}

// ---------------------------------------------------------------------------
// The real binary with DISKDB_STORAGE_FORMAT
// ---------------------------------------------------------------------------

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn server_command(db_path: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
    command
        .env("DISKDB_PATH", db_path)
        .env("DISKDB_PORT", "0")
        .env_remove("DISKDB_BIND")
        .env_remove("DISKDB_TCP")
        .env_remove("DISKDB_UNIX_SOCKET")
        .env_remove("DISKDB_UNIX_SOCKET_PERM")
        .env_remove("DISKDB_USE_TLS")
        .env_remove("DISKDB_SYNC")
        .env_remove("DISKDB_BACKUP_PATH")
        .env_remove("DISKDB_PASSWORD")
        .env_remove("DISKDB_PASSWORD_FILE")
        .env_remove("DISKDB_STORAGE_FORMAT")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Start the server, run the commands on one connection, stop the server.
fn serve(command: &mut Command, lines: &[&str]) -> Vec<String> {
    let mut child = KillOnDrop(command.spawn().unwrap());
    let port = common::wait_for_tcp_port(&mut child.0, DEADLINE);
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    let mut reader = BufReader::new(stream);
    let mut replies = Vec::new();
    for line in lines {
        reader.get_mut().write_all(line.as_bytes()).unwrap();
        reader.get_mut().write_all(b"\n").unwrap();
        let mut reply = String::new();
        assert!(reader.read_line(&mut reply).unwrap() > 0, "the server closed the connection after {:?}", line);
        replies.push(reply.trim_end().to_string());
    }
    replies
}

#[test]
fn the_server_creates_a_format_2_database_when_asked_and_keeps_serving_it() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("db");

    let replies = serve(
        server_command(&db_path).env("DISKDB_STORAGE_FORMAT", "2"),
        &["SET name Alice", "GET name", "RPUSH mylist a b", "LPUSH mylist c", "LLEN mylist", "INCR n", "TYPE mylist", "GET mylist"],
    );
    assert_eq!(replies, ["OK", "Alice", "2", "3", "3", "1", "list", &format!("ERROR: {}", WRONGTYPE)[..]]);
    assert_eq!(raw_open(&db_path).get(FORMAT_MARKER_KEY).unwrap(), Some(marker(2, 2).encode().to_vec()));
    assert_eq!(raw_open(&db_path).get(b"name").unwrap(), Some(hex("10 00 41 6c 69 63 65")));
    assert_eq!(raw_open(&db_path).get(b"mylist").unwrap(), Some(hex("21 00 03 01 63 01 61 01 62")));

    // Without the variable, and with it set to 1, the database stays format 2.
    let replies = serve(&mut server_command(&db_path), &["GET name", "INCR n"]);
    assert_eq!(replies, ["Alice", "2"]);
    let replies = serve(server_command(&db_path).env("DISKDB_STORAGE_FORMAT", "1"), &["INCR n", "APPEND name !"]);
    assert_eq!(replies, ["3", "6"]);
    assert_eq!(raw_open(&db_path).get(FORMAT_MARKER_KEY).unwrap(), Some(marker(2, 2).encode().to_vec()));
    assert_eq!(raw_open(&db_path).get(b"name").unwrap(), Some(hex("10 00 41 6c 69 63 65 21")));

    // A new database is format 2 by default, and an empty value means unset.
    for setting in [None, Some(""), Some("2"), Some(" 2 ")] {
        let db_path = dir.path().join(format!("default-{:?}", setting).replace(['"', ' '], "_"));
        let mut command = server_command(&db_path);
        if let Some(setting) = setting {
            command.env("DISKDB_STORAGE_FORMAT", setting);
        }
        assert_eq!(serve(&mut command, &["SET k v"]), ["OK"]);
        assert_eq!(raw_open(&db_path).get(FORMAT_MARKER_KEY).unwrap(), Some(marker(2, 2).encode().to_vec()), "{:?}", setting);
        assert_eq!(raw_open(&db_path).get(b"k").unwrap(), Some(hex("10 00 76")), "{:?}", setting);
    }
}

#[test]
fn the_server_creates_a_format_1_database_when_asked_and_keeps_serving_it() {
    let dir = TempDir::new().unwrap();
    let bincode_of = |value: &str| Some(bincode::serialize(&string(value)).unwrap());
    for setting in ["1", " 1 "] {
        let db_path = dir.path().join(format!("format1-{}", setting.len()));
        let replies = serve(
            server_command(&db_path).env("DISKDB_STORAGE_FORMAT", setting),
            &["SET name Alice", "GET name", "RPUSH mylist a b", "LLEN mylist", "SADD s b a c", "INCR n"],
        );
        assert_eq!(replies, ["OK", "Alice", "2", "2", "3", "1"], "{:?}", setting);
        assert_eq!(raw_open(&db_path).get(FORMAT_MARKER_KEY).unwrap(), Some(marker(1, 1).encode().to_vec()), "{:?}", setting);
        assert_eq!(raw_open(&db_path).get(b"name").unwrap(), bincode_of("Alice"), "{:?}", setting);
        let list = DataType::List(vec!["a".to_string(), "b".to_string()]);
        assert_eq!(raw_open(&db_path).get(b"mylist").unwrap(), Some(bincode::serialize(&list).unwrap()), "{:?}", setting);

        // Without the variable, where a new database would be format 2,
        // and with format 2 asked for, the database stays format 1: it is
        // served as it is and nothing in it is converted.
        let replies = serve(&mut server_command(&db_path), &["GET name", "INCR n", "LLEN mylist", "SCARD s"]);
        assert_eq!(replies, ["Alice", "2", "2", "3"], "{:?}", setting);
        let replies = serve(server_command(&db_path).env("DISKDB_STORAGE_FORMAT", "2"), &["INCR n", "APPEND name !"]);
        assert_eq!(replies, ["3", "6"], "{:?}", setting);
        assert_eq!(raw_open(&db_path).get(FORMAT_MARKER_KEY).unwrap(), Some(marker(1, 1).encode().to_vec()), "{:?}", setting);
        assert_eq!(raw_open(&db_path).get(b"name").unwrap(), bincode_of("Alice!"), "{:?}", setting);
        assert_eq!(raw_open(&db_path).get(b"n").unwrap(), bincode_of("3"), "{:?}", setting);
        assert_eq!(raw_open(&db_path).get(b"mylist").unwrap(), Some(bincode::serialize(&list).unwrap()), "{:?}", setting);
    }
}

#[test]
fn the_server_refuses_an_unknown_storage_format_setting() {
    for setting in ["3", "0", "two", "2.0", "-1"] {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("db");
        let mut child = KillOnDrop(server_command(&db_path).env("DISKDB_STORAGE_FORMAT", setting).spawn().unwrap());
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < DEADLINE, "the server kept running with DISKDB_STORAGE_FORMAT={}", setting);
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut stderr = String::new();
        child.0.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
        assert!(!status.success(), "{}: exit status {}", setting, status);
        assert!(stderr.contains("DISKDB_STORAGE_FORMAT"), "{}: stderr: {}", setting, stderr);
        assert!(stderr.contains("expected 1 or 2"), "{}: stderr: {}", setting, stderr);
        assert!(!db_path.exists(), "{}: a database was created", setting);
    }
}

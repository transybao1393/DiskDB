//! What each command puts into its one `WriteBatch`.
//!
//! A command is planned synchronously and then written as a single batch,
//! so its changes are all there after a crash or none is. These tests look
//! inside the batch: the records, their order, and that planning a command
//! writes nothing itself (the collection ID reservation aside).

use super::keys::{collection_range, directory_key, element_key, NEXT_CID_KEY, PART_MAIN};
use super::{Outcome, V2Engine};
use crate::config::SyncMode;
use crate::protocol::{Request, Response};
use crate::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use rocksdb::WriteBatch;
use tempfile::TempDir;

/// One operation of a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    DeleteRange(Vec<u8>, Vec<u8>),
}

/// Decode the serialized form of a batch: an 8-byte sequence number, a
/// 4-byte count, then one record per operation: a tag (`0` delete, `1` put,
/// `0x0f` range delete) and one or two length-prefixed byte strings.
fn operations(batch: &WriteBatch) -> Vec<Op> {
    let data = batch.data();
    let count = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
    let mut at = 12;
    let text = |at: &mut usize| -> Vec<u8> {
        let mut len = 0usize;
        let mut shift = 0;
        loop {
            let byte = data[*at];
            *at += 1;
            len |= usize::from(byte & 0x7f) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                break;
            }
        }
        let bytes = data[*at..*at + len].to_vec();
        *at += len;
        bytes
    };
    let mut ops = Vec::new();
    while at < data.len() {
        let tag = data[at];
        at += 1;
        ops.push(match tag {
            0x00 => Op::Delete(text(&mut at)),
            0x01 => {
                let key = text(&mut at);
                Op::Put(key, text(&mut at))
            }
            0x0f => {
                let from = text(&mut at);
                Op::DeleteRange(from, text(&mut at))
            }
            other => panic!("unexpected record tag {:#x} in a batch", other),
        });
    }
    assert_eq!(ops.len(), count, "the batch's count field disagrees with its records");
    assert_eq!(ops.len(), batch.len());
    ops
}

struct Fixture {
    storage: RocksDBStorage,
    _dir: TempDir,
}

impl Fixture {
    /// A format-2 database in which a set or hash of more than two entries
    /// is stored per element.
    fn new() -> Fixture {
        let dir = TempDir::new().unwrap();
        let options = StorageOptions {
            new_database_format: 2,
            sync_mode: SyncMode::No,
            inline_max_entries: 2,
            inline_max_bytes: 4096,
            ..StorageOptions::default()
        };
        let storage = RocksDBStorage::with_options(dir.path().join("db"), &options).unwrap();
        Fixture { storage, _dir: dir }
    }

    fn engine(&self) -> &V2Engine {
        self.storage.v2_engine().expect("a format-2 database")
    }

    fn sequence(&self) -> u64 {
        self.engine().db.latest_sequence_number()
    }

    /// Plan a command without writing it. Planning must write nothing.
    fn plan(&self, line: &str, now: u64) -> Outcome {
        let request = Request::parse(line).unwrap();
        let reserved = self.engine().db.get(NEXT_CID_KEY).unwrap();
        let before = self.sequence();
        let outcome = self.engine().plan(request, now).unwrap();
        let reservations = u64::from(self.engine().db.get(NEXT_CID_KEY).unwrap() != reserved);
        assert_eq!(self.sequence(), before + reservations, "planning {:?} wrote to the database", line);
        outcome
    }

    /// Plan a command, check that writing it is one batch, and return the
    /// reply and the batch's operations.
    async fn run(&self, line: &str) -> (Response, Vec<Op>) {
        self.run_at(line, 0).await
    }

    async fn run_at(&self, line: &str, now: u64) -> (Response, Vec<Op>) {
        let outcome = self.plan(line, now);
        let ops = outcome.batch.as_ref().map(operations).unwrap_or_default();
        if let Some(batch) = outcome.batch {
            let before = self.sequence();
            // The first batch that stores an expiry time also carries the
            // storage format marker, in the same batch.
            let marker_before = self.engine().marker();
            let stores_expiry = outcome.effects.expiry_writes > 0;
            self.engine().apply(batch, outcome.effects).await.unwrap();
            let marked = u64::from(self.engine().marker() != marker_before);
            assert_eq!(marked == 1, stores_expiry && marker_before.needs_expiry_mark(), "{:?}", line);
            // Every operation of a batch takes one sequence number, and
            // nothing else was written.
            assert_eq!(self.sequence(), before + ops.len() as u64 + marked, "{:?}", line);
        }
        (outcome.reply, ops)
    }
}

fn put(key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Op {
    Op::Put(key.as_ref().to_vec(), value.as_ref().to_vec())
}

fn delete(key: impl AsRef<[u8]>) -> Op {
    Op::Delete(key.as_ref().to_vec())
}

fn delete_collection(cid: u64) -> Op {
    let (from, to) = collection_range(cid);
    Op::DeleteRange(from.to_vec(), to.to_vec())
}

fn member(cid: u64, name: &str) -> Vec<u8> {
    element_key(cid, PART_MAIN, name.as_bytes())
}

fn cid_bytes(cid: u64) -> [u8; 8] {
    cid.to_be_bytes()
}

fn set_header(cid: u64, count: u8) -> Vec<u8> {
    [&[0x32, 0x00][..], &cid_bytes(cid), &[count]].concat()
}

fn hash_header(cid: u64, count: u8) -> Vec<u8> {
    [&[0x42, 0x00][..], &cid_bytes(cid), &[count]].concat()
}

#[tokio::test]
async fn a_set_changes_in_one_batch_whatever_its_encoding() {
    let db = Fixture::new();

    // Inline: the header alone.
    let (reply, ops) = db.run("SADD s b a").await;
    assert_eq!(reply, Response::Integer(2));
    assert_eq!(ops, [put("s", [0x31, 0x00, 0x02, 0x01, b'a', 0x01, b'b'])]);

    // Past the threshold: directory record, header and every member.
    let (reply, ops) = db.run("SADD s c b").await;
    assert_eq!(reply, Response::Integer(1));
    assert_eq!(
        ops,
        [
            put(directory_key(b"s"), cid_bytes(1)),
            put("s", set_header(1, 3)),
            put(member(1, "a"), ""),
            put(member(1, "b"), ""),
            put(member(1, "c"), ""),
        ]
    );

    // Per element: only the new members, and the header because the count
    // changed.
    let (reply, ops) = db.run("SADD s a d d e").await;
    assert_eq!(reply, Response::Integer(2));
    assert_eq!(ops, [put(member(1, "d"), ""), put(member(1, "e"), ""), put("s", set_header(1, 5))]);
    // Nothing new: nothing written.
    assert_eq!(db.run("SADD s a e").await, (Response::Integer(0), vec![]));

    // Removing some: their records and the header.
    let (reply, ops) = db.run("SREM s a zz e a").await;
    assert_eq!(reply, Response::Integer(2));
    assert_eq!(ops, [delete(member(1, "a")), delete(member(1, "e")), put("s", set_header(1, 3))]);
    assert_eq!(db.run("SREM s zz").await, (Response::Integer(0), vec![]));

    // Removing the rest: every record one by one, the header and the
    // directory record. No range delete is needed.
    let (reply, ops) = db.run("SREM s b c d").await;
    assert_eq!(reply, Response::Integer(3));
    assert_eq!(
        ops,
        [delete(member(1, "b")), delete(member(1, "c")), delete(member(1, "d")), delete("s"), delete(directory_key(b"s"))]
    );

    // The key starts again inline, and its next collection gets a new ID.
    let (_, ops) = db.run("SADD s x").await;
    assert_eq!(ops, [put("s", [0x31, 0x00, 0x01, 0x01, b'x'])]);
    let (_, ops) = db.run("SADD s y z").await;
    assert_eq!(ops[..2], [put(directory_key(b"s"), cid_bytes(2)), put("s", set_header(2, 3))]);

    // Reads write nothing.
    for line in ["SMEMBERS s", "SCARD s", "SISMEMBER s x", "TYPE s", "EXISTS s"] {
        assert!(db.plan(line, 0).batch.is_none(), "{}", line);
    }
}

#[tokio::test]
async fn a_hash_changes_in_one_batch_whatever_its_encoding() {
    let db = Fixture::new();
    db.run("HSET h a 1").await;
    db.run("HSET h b 2").await;
    let (reply, ops) = db.run("HSET h c 3").await;
    assert_eq!(reply, Response::Integer(1));
    assert_eq!(
        ops,
        [
            put(directory_key(b"h"), cid_bytes(1)),
            put("h", hash_header(1, 3)),
            put(member(1, "a"), "1"),
            put(member(1, "b"), "2"),
            put(member(1, "c"), "3"),
        ]
    );
    // A new field: its record and the header.
    let (reply, ops) = db.run("HSET h d 4").await;
    assert_eq!(reply, Response::Integer(1));
    assert_eq!(ops, [put(member(1, "d"), "4"), put("h", hash_header(1, 4))]);
    // A field that exists: its record only; the count did not change.
    let (reply, ops) = db.run("HSET h a one").await;
    assert_eq!(reply, Response::Integer(0));
    assert_eq!(ops, [put(member(1, "a"), "one")]);

    let (reply, ops) = db.run("HDEL h b nope").await;
    assert_eq!(reply, Response::Integer(1));
    assert_eq!(ops, [delete(member(1, "b")), put("h", hash_header(1, 3))]);
    let (reply, ops) = db.run("HDEL h a c d").await;
    assert_eq!(reply, Response::Integer(3));
    assert_eq!(
        ops,
        [delete(member(1, "a")), delete(member(1, "c")), delete(member(1, "d")), delete("h"), delete(directory_key(b"h"))]
    );
    for line in ["HGET h a", "HGETALL h", "HEXISTS h a"] {
        assert!(db.plan(line, 0).batch.is_none(), "{}", line);
    }
}

#[tokio::test]
async fn removing_or_replacing_a_per_element_collection_is_one_batch_with_its_range_delete() {
    let db = Fixture::new();
    db.run("SADD s a b c").await;
    db.run("HSET h a 1").await;
    db.run("HSET h b 2").await;
    db.run("HSET h c 3").await;
    db.run("SET plain v").await;

    // DEL of several keys: one batch; each per-element collection loses
    // its directory record, its elements (one range) and its header.
    let (reply, ops) = db.run("DEL s plain missing h").await;
    assert_eq!(reply, Response::Integer(3));
    assert_eq!(
        ops,
        [
            delete(directory_key(b"s")),
            delete_collection(1),
            delete("s"),
            delete("plain"),
            delete(directory_key(b"h")),
            delete_collection(2),
            delete("h"),
        ]
    );
    assert_eq!(db.run("DEL s h").await, (Response::Integer(0), vec![]));

    // SET over a per-element collection: the teardown, then the string.
    db.run("SADD s a b c").await;
    let (reply, ops) = db.run("SET s v").await;
    assert_eq!(reply, Response::Ok);
    assert_eq!(ops, [delete(directory_key(b"s")), delete_collection(3), put("s", [0x10, 0x00, b'v'])]);
}

#[tokio::test]
async fn an_expired_per_element_collection_goes_in_the_batch_of_the_write_that_finds_it() {
    let db = Fixture::new();
    // A per-element set with collection ID 7 that expires at 1000 ms.
    let expiring = [&[0x32, 0x01][..], &1000u64.to_be_bytes(), &cid_bytes(7), &[0x02]].concat();
    let plant = |db: &Fixture| {
        let raw = &db.engine().db;
        raw.put("old", &expiring).unwrap();
        raw.put(directory_key(b"old"), cid_bytes(7)).unwrap();
        raw.put(member(7, "a"), "").unwrap();
        raw.put(member(7, "b"), "").unwrap();
    };
    let teardown = [delete(directory_key(b"old")), delete_collection(7)];

    // A write that starts a new value replaces the header after the teardown.
    plant(&db);
    let (reply, ops) = db.run_at("SADD old x", 1000).await;
    assert_eq!(reply, Response::Integer(1));
    assert_eq!(ops, [&teardown[..], &[put("old", [0x31, 0x00, 0x01, 0x01, b'x'])]].concat());

    // A write that finds nothing to do removes the expired value whole.
    for line in ["SREM old a", "HDEL old a", "LPOP old", "DEL old", "ZREM old a", "JSON.DEL old $"] {
        plant(&db);
        let (_, ops) = db.run_at(line, 1000).await;
        assert_eq!(ops, [&teardown[..], &[delete("old")]].concat(), "{}", line);
    }

    // A new collection big enough to be per-element: the old one's teardown
    // comes first, so that the new directory record is the one that stays.
    plant(&db);
    let (_, ops) = db.run_at("SADD old x y z", 1000).await;
    assert_eq!(ops[..2], teardown);
    assert_eq!(ops[2], put(directory_key(b"old"), cid_bytes(1)));
    assert_eq!(ops[3], put("old", set_header(1, 3)));
    assert_eq!(db.engine().db.get(directory_key(b"old")).unwrap(), Some(cid_bytes(1).to_vec()));
    assert_eq!(db.engine().db.get(member(7, "a")).unwrap(), None);
    assert_eq!(db.engine().db.get(member(1, "x")).unwrap(), Some(vec![]));

    // Before its time the same record is a live set, and a write keeps the
    // expiry in the header it rewrites.
    plant(&db);
    let (reply, ops) = db.run_at("SADD old c", 999).await;
    assert_eq!(reply, Response::Integer(1));
    let rewritten = [&[0x32, 0x01][..], &1000u64.to_be_bytes(), &cid_bytes(7), &[0x03]].concat();
    assert_eq!(ops, [put(member(7, "c"), ""), put("old", rewritten)]);
}

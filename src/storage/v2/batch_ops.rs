//! Reading the operations of a `WriteBatch` from its bytes, and joining
//! batches.
//!
//! The `rocksdb` crate can iterate a batch, but its iteration ends without
//! a word at the first range delete, and a teardown puts a range delete
//! near the front of its batch. A transaction has to know every operation
//! of every command it runs, so the bytes are read here instead.
//!
//! The layout is RocksDB's (`db/write_batch.cc`): a 12-byte header, the
//! sequence number as 8 little-endian bytes and the number of operations as
//! 4, then one record per operation: a tag byte and one or two strings,
//! each a varint32 length followed by that many bytes. Only the tags of the
//! default column family that a DiskDB writer produces are understood; any
//! other tag is an error, never skipped, because what follows an unknown
//! record cannot be found.

use crate::error::{DiskDBError, Result};
use rocksdb::WriteBatch;

/// The length of the header of a batch.
pub(crate) const HEADER_LEN: usize = 12;

const TAG_DELETE: u8 = 0x0;
const TAG_PUT: u8 = 0x1;
const TAG_SINGLE_DELETE: u8 = 0x7;
const TAG_DELETE_RANGE: u8 = 0xF;

/// One operation of a batch, in the order it was added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op<'a> {
    Put(&'a [u8], &'a [u8]),
    Delete(&'a [u8]),
    /// Every key from the first, inclusive, to the second, exclusive.
    DeleteRange(&'a [u8], &'a [u8]),
}

fn malformed(what: &str) -> DiskDBError {
    DiskDBError::Database(format!("A write batch could not be read: {}", what))
}

fn varint32(data: &[u8], at: &mut usize) -> Result<usize> {
    let mut value = 0u32;
    for shift in [0, 7, 14, 21, 28] {
        let byte = *data.get(*at).ok_or_else(|| malformed("a length is cut short"))?;
        *at += 1;
        value |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value as usize);
        }
    }
    Err(malformed("a length is longer than five bytes"))
}

fn string<'a>(data: &'a [u8], at: &mut usize) -> Result<&'a [u8]> {
    let len = varint32(data, at)?;
    let end = at.checked_add(len).filter(|end| *end <= data.len()).ok_or_else(|| malformed("a string is cut short"))?;
    let bytes = &data[*at..end];
    *at = end;
    Ok(bytes)
}

/// The operations of the batch whose bytes are `data`
/// ([`WriteBatch::data`]).
pub(crate) fn operations(data: &[u8]) -> Result<Vec<Op<'_>>> {
    if data.len() < HEADER_LEN {
        return Err(malformed("it is shorter than its header"));
    }
    let announced = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
    let mut ops = Vec::with_capacity(announced.min(data.len()));
    let mut at = HEADER_LEN;
    while at < data.len() {
        let tag = data[at];
        at += 1;
        ops.push(match tag {
            TAG_PUT => {
                let key = string(data, &mut at)?;
                Op::Put(key, string(data, &mut at)?)
            }
            TAG_DELETE | TAG_SINGLE_DELETE => Op::Delete(string(data, &mut at)?),
            TAG_DELETE_RANGE => {
                let from = string(data, &mut at)?;
                Op::DeleteRange(from, string(data, &mut at)?)
            }
            other => return Err(malformed(&format!("unknown record tag {:#04x}", other))),
        });
    }
    if ops.len() != announced {
        return Err(malformed(&format!("it announces {} operations and holds {}", announced, ops.len())));
    }
    Ok(ops)
}

/// Batches joined into one: the operations of every batch added, in the
/// order they were added. Written as one batch, they are applied together
/// or not at all.
#[derive(Default)]
pub(crate) struct Joined {
    /// The records of the batches, without their headers.
    records: Vec<u8>,
    count: u32,
}

impl Joined {
    /// Add the operations of the batch whose bytes are `data`.
    pub(crate) fn add(&mut self, data: &[u8]) -> Result<()> {
        if data.len() < HEADER_LEN {
            return Err(malformed("it is shorter than its header"));
        }
        let count = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
        self.count =
            self.count.checked_add(count).ok_or_else(|| malformed("a transaction holds too many operations"))?;
        self.records.extend_from_slice(&data[HEADER_LEN..]);
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The one batch.
    pub(crate) fn into_batch(self) -> WriteBatch {
        let mut data = Vec::with_capacity(HEADER_LEN + self.records.len());
        // The sequence number is assigned when the batch is written.
        data.extend_from_slice(&[0; 8]);
        data.extend_from_slice(&self.count.to_le_bytes());
        data.extend_from_slice(&self.records);
        WriteBatch::from_data(&data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rocksdb::DB;

    /// A small generator of repeatable numbers.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn bytes(&mut self) -> Vec<u8> {
            // Lengths on both sides of what one, two and three varint
            // bytes can say.
            let len = match self.next() % 12 {
                0 => 0,
                1 => 127,
                2 => 128,
                3 => 16_383,
                4 => 16_384,
                5 => 70_000,
                _ => (self.next() % 40) as usize,
            };
            (0..len).map(|_| self.next() as u8).collect()
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Owned {
        Put(Vec<u8>, Vec<u8>),
        Delete(Vec<u8>),
        DeleteRange(Vec<u8>, Vec<u8>),
    }

    fn owned(ops: &[Op<'_>]) -> Vec<Owned> {
        ops.iter()
            .map(|op| match op {
                Op::Put(key, value) => Owned::Put(key.to_vec(), value.to_vec()),
                Op::Delete(key) => Owned::Delete(key.to_vec()),
                Op::DeleteRange(from, to) => Owned::DeleteRange(from.to_vec(), to.to_vec()),
            })
            .collect()
    }

    fn random_batch(rng: &mut Rng) -> (WriteBatch, Vec<Owned>) {
        let mut batch = WriteBatch::default();
        let mut expected = Vec::new();
        for _ in 0..rng.next() % 9 {
            match rng.next() % 3 {
                0 => {
                    let (key, value) = (rng.bytes(), rng.bytes());
                    batch.put(&key, &value);
                    expected.push(Owned::Put(key, value));
                }
                1 => {
                    let key = rng.bytes();
                    batch.delete(&key);
                    expected.push(Owned::Delete(key));
                }
                _ => {
                    let (from, to) = (rng.bytes(), rng.bytes());
                    batch.delete_range(&from, &to);
                    expected.push(Owned::DeleteRange(from, to));
                }
            }
        }
        (batch, expected)
    }

    #[test]
    fn the_operations_of_batches_built_by_the_crate_are_read_back() {
        let mut rng = Rng(0x00D1_5CDB);
        for _ in 0..400 {
            let (batch, expected) = random_batch(&mut rng);
            assert_eq!(owned(&operations(batch.data()).unwrap()), expected);
            assert_eq!(batch.len(), expected.len());
        }
    }

    #[test]
    fn joined_batches_hold_the_operations_of_each_in_order() {
        let mut rng = Rng(77);
        for _ in 0..100 {
            let mut joined = Joined::default();
            let mut expected = Vec::new();
            for _ in 0..rng.next() % 5 {
                let (batch, ops) = random_batch(&mut rng);
                joined.add(batch.data()).unwrap();
                expected.extend(ops);
            }
            assert_eq!(joined.is_empty(), expected.is_empty());
            let batch = joined.into_batch();
            assert_eq!(batch.len(), expected.len());
            assert_eq!(owned(&operations(batch.data()).unwrap()), expected);
        }
    }

    #[test]
    fn a_joined_batch_is_applied_in_order_by_the_database() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = DB::open_default(dir.path()).unwrap();
        db.put(b"b", b"old").unwrap();
        let mut first = WriteBatch::default();
        first.put(b"a", b"1");
        first.put(b"b", b"1");
        first.put(b"c", b"1");
        let mut second = WriteBatch::default();
        // A range delete after the puts it covers removes them; a put
        // after the range delete stays.
        second.delete_range(b"b".as_slice(), b"d".as_slice());
        second.put(b"c", b"2");
        second.delete(b"a");
        let mut joined = Joined::default();
        joined.add(first.data()).unwrap();
        joined.add(second.data()).unwrap();
        db.write(joined.into_batch()).unwrap();
        assert_eq!(db.get(b"a").unwrap(), None);
        assert_eq!(db.get(b"b").unwrap(), None);
        assert_eq!(db.get(b"c").unwrap(), Some(b"2".to_vec()));
    }

    #[test]
    fn what_is_not_a_batch_of_known_records_is_refused() {
        assert!(operations(&[0; 11]).is_err());
        // A count that the records do not bear out.
        let mut batch = WriteBatch::default();
        batch.put(b"k", b"v");
        let mut data = batch.data().to_vec();
        data[8] = 2;
        assert!(operations(&data).is_err());
        // A cut string.
        let data = batch.data();
        assert!(operations(&data[..data.len() - 1]).is_err());
        // A tag of a column family, a merge, and one that does not exist.
        for tag in [0x2u8, 0x4, 0x5, 0xE, 0x3, 0x40] {
            let mut data = batch.data().to_vec();
            data[HEADER_LEN] = tag;
            assert!(operations(&data).is_err(), "tag {:#x}", tag);
        }
    }
}

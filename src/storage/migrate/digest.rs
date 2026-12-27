//! The content digest of a database: one number per logical record, added
//! up so that the order in which records arrive does not matter.
//!
//! Every key and every element is written out in a canonical form and
//! hashed with SipHash-2-4 under a fixed key. The digest is the count of
//! keys, the count of elements, and the wrapping sum and the exclusive-or of
//! all the hashes.
//!
//! | Record | Canonical bytes |
//! |---|---|
//! | Key | `4b`, `bstr(key)`, type (1 byte), then `00` or `01` and the expiry time as 8 big-endian bytes |
//! | Element | `45`, `bstr(key)`, type, `varint(index)`, payload |
//!
//! `index` is the position (from 0) of a list item or stream entry within
//! its key, and 0 for everything else. That is what makes the digest depend
//! on order exactly where the data model does: lists and streams are
//! sequences; sets and hashes are not; and a sorted set's order is a
//! function of its `(score, member)` pairs, which are in the payload.
//!
//! | Element | Payload |
//! |---|---|
//! | string or JSON text, list item, set member | `bstr` |
//! | hash field | `bstr(field)`, `bstr(value)` |
//! | sorted-set member | `bstr(member)`, `score8` |
//! | stream entry | `bstr(id)`, `varint(m)`, then `m` times `bstr(field)`, `bstr(value)`, in the entry's stored order |
//!
//! The order of an entry's fields, and a field that is there twice, are
//! data: two entries with the same pairs in another order have different
//! digests.

use super::{Element, ExportSink, KeyInfo, Problem};
use crate::error::{DiskDBError, Result};
use crate::storage::v2::codec::{put_bstr, put_u64be, put_varint};
use crate::storage::v2::header::ValueType;
use std::fmt;

/// `DiskDBv2` as a little-endian word.
const K0: u64 = 0x3276_4244_6b73_6944;
/// `migrate\0` as a little-endian word.
const K1: u64 = 0x0065_7461_7267_696d;

/// SipHash-2-4 of `message` under the key `(k0, k1)`.
pub fn siphash24(k0: u64, k1: u64, message: &[u8]) -> u64 {
    let mut v0 = k0 ^ 0x736f_6d65_7073_6575;
    let mut v1 = k1 ^ 0x646f_7261_6e64_6f6d;
    let mut v2 = k0 ^ 0x6c79_6765_6e65_7261;
    let mut v3 = k1 ^ 0x7465_6462_7974_6573;

    macro_rules! round {
        () => {
            v0 = v0.wrapping_add(v1);
            v1 = v1.rotate_left(13);
            v1 ^= v0;
            v0 = v0.rotate_left(32);
            v2 = v2.wrapping_add(v3);
            v3 = v3.rotate_left(16);
            v3 ^= v2;
            v0 = v0.wrapping_add(v3);
            v3 = v3.rotate_left(21);
            v3 ^= v0;
            v2 = v2.wrapping_add(v1);
            v1 = v1.rotate_left(17);
            v1 ^= v2;
            v2 = v2.rotate_left(32);
        };
    }

    let mut chunks = message.chunks_exact(8);
    for chunk in &mut chunks {
        let mut word = [0u8; 8];
        word.copy_from_slice(chunk);
        let m = u64::from_le_bytes(word);
        v3 ^= m;
        round!();
        round!();
        v0 ^= m;
    }
    let tail = chunks.remainder();
    let mut last = [0u8; 8];
    last[..tail.len()].copy_from_slice(tail);
    last[7] = message.len() as u8;
    let m = u64::from_le_bytes(last);
    v3 ^= m;
    round!();
    round!();
    v0 ^= m;

    v2 ^= 0xff;
    round!();
    round!();
    round!();
    round!();
    v0 ^ v1 ^ v2 ^ v3
}

/// The hash of one canonical record.
pub fn record_hash(record: &[u8]) -> u64 {
    siphash24(K0, K1, record)
}

/// The sortable form of a score, defined for every bit pattern (a NaN
/// included, which format 2 cannot store but old format-1 data may hold).
pub(crate) fn score_bits(score: f64) -> u64 {
    let bits = score.to_bits();
    if bits >> 63 == 1 {
        !bits
    } else {
        bits ^ 0x8000_0000_0000_0000
    }
}

/// The content digest of a database, or of a part of one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MigrationDigest {
    /// Number of keys.
    pub keys: u64,
    /// Number of elements, over all keys.
    pub elements: u64,
    /// Wrapping sum of the hashes of all records.
    pub sum: u64,
    /// Exclusive-or of the hashes of all records.
    pub xor: u64,
}

impl fmt::Display for MigrationDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}{:016x} ({} keys, {} elements)", self.sum, self.xor, self.keys, self.elements)
    }
}

/// How many keys of each type an export delivered.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TypeCounts {
    pub strings: u64,
    pub lists: u64,
    pub sets: u64,
    pub hashes: u64,
    pub sorted_sets: u64,
    pub json: u64,
    pub streams: u64,
}

impl TypeCounts {
    fn count(&mut self, value_type: ValueType) {
        *match value_type {
            ValueType::String => &mut self.strings,
            ValueType::List => &mut self.lists,
            ValueType::Set => &mut self.sets,
            ValueType::Hash => &mut self.hashes,
            ValueType::ZSet => &mut self.sorted_sets,
            ValueType::Json => &mut self.json,
            ValueType::Stream => &mut self.streams,
        } += 1;
    }
}

impl fmt::Display for TypeCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} strings, {} lists, {} sets, {} hashes, {} sorted sets, {} JSON documents, {} streams",
            self.strings, self.lists, self.sets, self.hashes, self.sorted_sets, self.json, self.streams
        )
    }
}

/// The canonical bytes of a key record.
pub fn key_record(out: &mut Vec<u8>, key: &[u8], value_type: ValueType, expiry_ms: Option<u64>) {
    out.clear();
    out.push(b'K');
    put_bstr(out, key);
    out.push(value_type as u8);
    match expiry_ms {
        None => out.push(0),
        Some(expiry_ms) => {
            out.push(1);
            put_u64be(out, expiry_ms);
        }
    }
}

/// The canonical bytes of an element record. `index` is the element's
/// position within its key; it is used for list items and stream entries
/// only.
pub fn element_record(out: &mut Vec<u8>, key: &[u8], value_type: ValueType, index: u64, element: &Element<'_>) {
    out.clear();
    out.push(b'E');
    put_bstr(out, key);
    out.push(value_type as u8);
    match element {
        Element::ListItem(_) | Element::StreamEntry { .. } => put_varint(out, index),
        _ => put_varint(out, 0),
    }
    match element {
        Element::Scalar(bytes) | Element::ListItem(bytes) | Element::SetMember(bytes) => put_bstr(out, bytes),
        Element::HashField { field, value } => {
            put_bstr(out, field);
            put_bstr(out, value);
        }
        Element::ZsetMember { member, score } => {
            put_bstr(out, member);
            put_u64be(out, score_bits(*score));
        }
        Element::StreamEntry { id, fields } => {
            put_bstr(out, id);
            put_varint(out, fields.len() as u64);
            for (field, value) in fields.iter() {
                put_bstr(out, field);
                put_bstr(out, value);
            }
        }
    }
}

/// A sink that computes the digest of what it is given.
#[derive(Default)]
pub struct DigestSink {
    digest: MigrationDigest,
    types: TypeCounts,
    key: Vec<u8>,
    value_type: Option<ValueType>,
    index: u64,
    scratch: Vec<u8>,
}

impl DigestSink {
    pub fn new() -> DigestSink {
        DigestSink::default()
    }

    /// The digest of everything delivered so far.
    pub fn digest(&self) -> MigrationDigest {
        self.digest
    }

    /// Keys delivered so far, by type.
    pub fn types(&self) -> TypeCounts {
        self.types
    }

    fn add(&mut self) {
        let hash = record_hash(&self.scratch);
        self.digest.sum = self.digest.sum.wrapping_add(hash);
        self.digest.xor ^= hash;
    }
}

impl ExportSink for DigestSink {
    fn begin_key(&mut self, info: &KeyInfo<'_>) -> Result<()> {
        self.key.clear();
        self.key.extend_from_slice(info.key);
        self.value_type = Some(info.value_type);
        self.index = 0;
        key_record(&mut self.scratch, info.key, info.value_type, info.expiry_ms);
        self.add();
        self.digest.keys += 1;
        self.types.count(info.value_type);
        Ok(())
    }

    fn element(&mut self, element: &Element<'_>) -> Result<()> {
        let value_type =
            self.value_type.ok_or_else(|| DiskDBError::Database("An element was exported outside a key".to_string()))?;
        element_record(&mut self.scratch, &self.key, value_type, self.index, element);
        self.add();
        self.index += 1;
        self.digest.elements += 1;
        Ok(())
    }

    fn end_key(&mut self) -> Result<()> {
        self.value_type = None;
        Ok(())
    }

    /// A digest has nothing to add for a record that was not exported.
    fn problem(&mut self, _key: &[u8], _problem: &Problem) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siphash_reproduces_the_published_vector() {
        let key: Vec<u8> = (0u8..16).collect();
        let k0 = u64::from_le_bytes(key[..8].try_into().unwrap());
        let k1 = u64::from_le_bytes(key[8..].try_into().unwrap());
        let message: Vec<u8> = (0u8..15).collect();
        assert_eq!(siphash24(k0, k1, &message), 0xa129_ca61_49be_45e5);
        // The first entries of the reference implementation's table
        // (messages of 0, 1 and 8 bytes), read as little-endian words.
        assert_eq!(siphash24(k0, k1, &[]), 0x726f_db47_dd0e_0e31);
        assert_eq!(siphash24(k0, k1, &[0]), 0x74f8_39c5_93dc_67fd);
        assert_eq!(siphash24(k0, k1, &message[..8]), 0x93f5_f579_9a93_2462);
    }

    #[test]
    fn the_fixed_key_spells_its_name() {
        assert_eq!(&K0.to_le_bytes(), b"DiskDBv2");
        assert_eq!(&K1.to_le_bytes(), b"migrate\0");
    }
}

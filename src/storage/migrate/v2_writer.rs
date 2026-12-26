//! The writer of storage format 2.
//!
//! A key's elements are kept in memory only while the key can still be an
//! inline value: at most `inline_max_entries` of them and
//! `inline_max_bytes` of encoded header record, the same rule the format-2
//! engine applies when it writes. A collection that is announced with more
//! entries than that is written per element from its first element; one
//! that outgrows the byte limit on the way is moved to per-element records
//! at that moment. From then on every element goes straight into a write
//! batch, so the writer's memory does not grow with the collection.
//!
//! A stream whose IDs are not all canonical and increasing is the
//! exception: it is always one inline record with the `FREEFORM` flag,
//! whatever its size, as the format requires.
//!
//! The destination is private until the migration swaps it in, so a key
//! need not be written in one batch, and the writes skip the write-ahead
//! log.

use super::v1_writer::unlogged;
use super::{show_key, Element, ExportSink, FormatWriter, KeyInfo};
use crate::error::{DiskDBError, Result};
use crate::storage::v2::cid::{encode_next_cid, FIRST_CID};
use crate::storage::v2::codec::{bstr_len, encode_score, put_varint, strict_stream_id, varint_len};
use crate::storage::v2::header::{
    begin_record, per_element_record, CountedBody, Encoding, ListBody, PerElementBody, StreamBody, ValueType,
};
use crate::storage::v2::inline;
use crate::storage::v2::keys::{self, PART_MAIN, PART_SCORE_INDEX};
use crate::storage::v2::V2Options;
use rocksdb::{WriteBatch, DB};

/// Puts are gathered into batches of about this size.
const BATCH_BYTES: usize = 4 * 1024 * 1024;
const BATCH_PUTS: usize = 1000;

/// The position of the first item of a list written per element (the
/// engine's `FIRST_POSITION`).
pub const FIRST_LIST_POSITION: u64 = 1 << 63;

/// An element held while its key may still be inline.
enum Held {
    Bytes(Vec<u8>),
    Pair(Vec<u8>, Vec<u8>),
    Scored(u64, Vec<u8>),
    Entry { id: Vec<u8>, fields: Vec<(Vec<u8>, Vec<u8>)> },
}

enum Mode {
    /// Between keys.
    Idle,
    /// Collecting the elements of a value that is, so far, inline.
    Holding {
        held: Vec<Held>,
        /// Length of the inline header record with the elements held so far.
        record_len: usize,
        /// A `FREEFORM` stream: inline at any size.
        always_inline: bool,
    },
    /// Writing element records under a collection ID.
    PerElement { cid: u64, last_id: (u64, u64) },
}

/// Writes a format-2 database.
pub struct V2Writer<'a> {
    db: &'a DB,
    options: V2Options,
    batch: WriteBatch,
    next_cid: u64,
    mode: Mode,
    key: Vec<u8>,
    value_type: ValueType,
    expiry_ms: Option<u64>,
    strict: bool,
    expected: u64,
    received: u64,
    scratch: Vec<u8>,
}

impl<'a> V2Writer<'a> {
    /// A writer into `db`, which must be a new, private database.
    pub fn new(db: &'a DB, options: V2Options) -> V2Writer<'a> {
        V2Writer {
            db,
            options,
            batch: WriteBatch::default(),
            next_cid: FIRST_CID,
            mode: Mode::Idle,
            key: Vec::new(),
            value_type: ValueType::String,
            expiry_ms: None,
            strict: false,
            expected: 0,
            received: 0,
            scratch: Vec::new(),
        }
    }

    fn error(&self, reason: &str) -> DiskDBError {
        DiskDBError::Database(format!("Cannot write key {} in storage format 2: {}", show_key(&self.key), reason))
    }

    fn write_batch(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.batch);
        Ok(self.db.write_opt(batch, &unlogged())?)
    }

    fn write_batch_if_large(&mut self) -> Result<()> {
        if self.batch.len() >= BATCH_PUTS || self.batch.size_in_bytes() >= BATCH_BYTES {
            self.write_batch()?;
        }
        Ok(())
    }

    /// Length of the fixed part of the key's header record.
    fn fixed_len(&self) -> usize {
        2 + if self.expiry_ms.is_some() { 8 } else { 0 }
    }

    /// Give the key a collection ID and its directory record.
    fn begin_collection(&mut self) -> Result<u64> {
        let cid = self.next_cid;
        if !keys::is_valid_cid(cid) || !keys::is_valid_cid(cid + 1) {
            return Err(self.error("the collection ID space is exhausted"));
        }
        self.next_cid += 1;
        self.batch.put(keys::directory_key(&self.key), cid.to_be_bytes());
        Ok(cid)
    }

    /// Check an element against the key's type and turn it into its
    /// stored form: sorted-set scores become `score8`, stream fields are
    /// put in ascending order.
    fn hold(&self, element: &Element<'_>) -> Result<Held> {
        Ok(match (self.value_type, element) {
            (ValueType::String | ValueType::Json, Element::Scalar(bytes))
            | (ValueType::List, Element::ListItem(bytes))
            | (ValueType::Set, Element::SetMember(bytes)) => Held::Bytes(bytes.to_vec()),
            (ValueType::Hash, Element::HashField { field, value }) => Held::Pair(field.to_vec(), value.to_vec()),
            (ValueType::ZSet, Element::ZsetMember { member, score }) => {
                let score8 = encode_score(*score).ok_or_else(|| self.error("a score is NaN, which format 2 cannot store"))?;
                Held::Scored(score8, member.to_vec())
            }
            (ValueType::Stream, Element::StreamEntry { id, fields }) => {
                let mut fields: Vec<(Vec<u8>, Vec<u8>)> =
                    fields.iter().map(|(field, value)| (field.to_vec(), value.to_vec())).collect();
                fields.sort_unstable();
                if fields.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                    return Err(self.error("a stream entry names a field twice"));
                }
                Held::Entry { id: id.to_vec(), fields }
            }
            _ => return Err(self.error("an element is not of the key's type")),
        })
    }

    /// Bytes `held` adds to an inline record.
    fn inline_len(held: &Held) -> usize {
        match held {
            Held::Bytes(bytes) => bstr_len(bytes.len()),
            Held::Pair(field, value) => bstr_len(field.len()) + bstr_len(value.len()),
            Held::Scored(_, member) => 8 + bstr_len(member.len()),
            Held::Entry { id, fields } => {
                bstr_len(id.len())
                    + varint_len(fields.len() as u64)
                    + fields.iter().map(|(field, value)| bstr_len(field.len()) + bstr_len(value.len())).sum::<usize>()
            }
        }
    }

    /// Put the record or records of one element of a per-element
    /// collection. `index` is the element's position within the key.
    fn put_element(&mut self, cid: u64, index: u64, held: &Held, last_id: &mut (u64, u64)) -> Result<()> {
        match held {
            Held::Bytes(bytes) if self.value_type == ValueType::List => {
                let position = FIRST_LIST_POSITION
                    .checked_add(index)
                    .ok_or_else(|| self.error("the list has more items than a list can hold"))?;
                self.batch.put(keys::element_key(cid, PART_MAIN, &position.to_be_bytes()), bytes);
            }
            Held::Bytes(member) => self.batch.put(keys::element_key(cid, PART_MAIN, member), []),
            Held::Pair(field, value) => self.batch.put(keys::element_key(cid, PART_MAIN, field), value),
            Held::Scored(score8, member) => {
                let mut index_suffix = Vec::with_capacity(8 + member.len());
                index_suffix.extend_from_slice(&score8.to_be_bytes());
                index_suffix.extend_from_slice(member);
                self.batch.put(keys::element_key(cid, PART_SCORE_INDEX, &index_suffix), []);
                self.batch.put(keys::element_key(cid, PART_MAIN, member), score8.to_be_bytes());
            }
            Held::Entry { id, fields } => {
                let parsed = strict_stream_id(id)
                    .filter(|parsed| index == 0 || (parsed.ms, parsed.seq) > *last_id)
                    .ok_or_else(|| self.error("a stream announced as canonical holds an ID that is not, or not in order"))?;
                *last_id = (parsed.ms, parsed.seq);
                let mut suffix = [0u8; 16];
                suffix[..8].copy_from_slice(&parsed.ms.to_be_bytes());
                suffix[8..].copy_from_slice(&parsed.seq.to_be_bytes());
                self.scratch.clear();
                inline::encode_hash(&mut self.scratch, fields.iter().map(|(field, value)| (field.as_slice(), value.as_slice())));
                self.batch.put(keys::element_key(cid, PART_MAIN, &suffix), &self.scratch);
            }
        }
        self.write_batch_if_large()
    }

    /// Write the inline (or raw) header record of the key from the
    /// elements held.
    fn put_inline(&mut self, mut held: Vec<Held>, freeform: bool) -> Result<()> {
        let mut record =
            begin_record(self.value_type, if self.value_type.is_raw() { Encoding::Raw } else { Encoding::Inline }, freeform, self.expiry_ms, 0);
        let duplicate = |what: &str| self.error(&format!("{} appears more than once", what));
        match self.value_type {
            ValueType::String | ValueType::Json => match held.first() {
                Some(Held::Bytes(bytes)) => record.extend_from_slice(bytes),
                _ => return Err(self.error("a string or JSON value is exactly one element")),
            },
            ValueType::List | ValueType::Set => {
                let mut items: Vec<&[u8]> = held
                    .iter()
                    .map(|held| match held {
                        Held::Bytes(bytes) => bytes.as_slice(),
                        _ => &[],
                    })
                    .collect();
                if self.value_type == ValueType::Set {
                    items.sort_unstable();
                    if items.windows(2).any(|pair| pair[0] == pair[1]) {
                        return Err(duplicate("a set member"));
                    }
                }
                inline::encode_list(&mut record, items);
            }
            ValueType::Hash => {
                let mut pairs: Vec<(&[u8], &[u8])> = held
                    .iter()
                    .map(|held| match held {
                        Held::Pair(field, value) => (field.as_slice(), value.as_slice()),
                        _ => (&[][..], &[][..]),
                    })
                    .collect();
                pairs.sort_unstable();
                if pairs.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                    return Err(duplicate("a hash field"));
                }
                inline::encode_hash(&mut record, pairs);
            }
            ValueType::ZSet => {
                let mut entries: Vec<(u64, &[u8])> = held
                    .iter()
                    .map(|held| match held {
                        Held::Scored(score8, member) => (*score8, member.as_slice()),
                        _ => (0, &[][..]),
                    })
                    .collect();
                entries.sort_unstable();
                if !inline::zset_members_are_unique(&entries) {
                    return Err(duplicate("a sorted-set member"));
                }
                inline::encode_zset(&mut record, entries);
            }
            ValueType::Stream => {
                put_varint(&mut record, held.len() as u64);
                for held in &held {
                    if let Held::Entry { id, fields } = held {
                        inline::put_stream_entry(
                            &mut record,
                            id,
                            fields.iter().map(|(field, value)| (field.as_slice(), value.as_slice())),
                        );
                    }
                }
            }
        }
        held.clear();
        self.batch.put(&self.key, record);
        self.write_batch_if_large()
    }
}

impl ExportSink for V2Writer<'_> {
    fn begin_key(&mut self, info: &KeyInfo<'_>) -> Result<()> {
        self.key.clear();
        self.key.extend_from_slice(info.key);
        self.value_type = info.value_type;
        self.expiry_ms = info.expiry_ms;
        self.strict = info.stream_strict;
        self.expected = info.len;
        self.received = 0;
        if info.key.first() == Some(&0) {
            return Err(self.error("the key starts with a NUL byte, which is reserved"));
        }
        let always_inline = match info.value_type {
            ValueType::String | ValueType::Json => {
                if info.len != 1 {
                    return Err(self.error("a string or JSON value is exactly one element"));
                }
                true
            }
            ValueType::Stream => !info.stream_strict,
            _ => false,
        };
        self.mode = if !always_inline && info.len > self.options.inline_max_entries as u64 {
            Mode::PerElement { cid: self.begin_collection()?, last_id: (0, 0) }
        } else {
            let record_len = self.fixed_len() + if info.value_type.is_raw() { 0 } else { varint_len(info.len) };
            Mode::Holding { held: Vec::new(), record_len, always_inline }
        };
        Ok(())
    }

    fn element(&mut self, element: &Element<'_>) -> Result<()> {
        let element = self.hold(element)?;
        let index = self.received;
        self.received += 1;
        if self.received > self.expected {
            return Err(self.error("the reader delivered more elements than it announced"));
        }
        match std::mem::replace(&mut self.mode, Mode::Idle) {
            Mode::Idle => Err(self.error("an element arrived outside a key")),
            Mode::PerElement { cid, mut last_id } => {
                self.put_element(cid, index, &element, &mut last_id)?;
                self.mode = Mode::PerElement { cid, last_id };
                Ok(())
            }
            Mode::Holding { mut held, record_len, always_inline } => {
                let record_len = record_len + Self::inline_len(&element);
                held.push(element);
                if always_inline || record_len <= self.options.inline_max_bytes {
                    self.mode = Mode::Holding { held, record_len, always_inline };
                    return Ok(());
                }
                // Too long for an inline record: everything held becomes
                // element records, and so does everything that follows.
                let cid = self.begin_collection()?;
                let mut last_id = (0, 0);
                for (index, element) in held.iter().enumerate() {
                    self.put_element(cid, index as u64, element, &mut last_id)?;
                }
                self.mode = Mode::PerElement { cid, last_id };
                Ok(())
            }
        }
    }

    fn end_key(&mut self) -> Result<()> {
        if self.received != self.expected {
            return Err(self.error(&format!(
                "the reader announced {} elements and delivered {}",
                self.expected, self.received
            )));
        }
        match std::mem::replace(&mut self.mode, Mode::Idle) {
            Mode::Idle => Err(self.error("a key ended that never began")),
            Mode::Holding { held, .. } => {
                let freeform = self.value_type == ValueType::Stream && !self.strict;
                self.put_inline(held, freeform)
            }
            Mode::PerElement { cid, last_id } => {
                let count = self.received;
                let body = match self.value_type {
                    ValueType::List => {
                        PerElementBody::List(ListBody { cid, head: FIRST_LIST_POSITION, tail: FIRST_LIST_POSITION + count })
                    }
                    ValueType::Stream => {
                        PerElementBody::Stream(StreamBody { cid, count, last_ms: last_id.0, last_seq: last_id.1 })
                    }
                    _ => PerElementBody::Counted(CountedBody { cid, count }),
                };
                self.batch.put(&self.key, per_element_record(self.value_type, self.expiry_ms, &body));
                self.write_batch_if_large()
            }
        }
    }
}

impl FormatWriter for V2Writer<'_> {
    fn format_version(&self) -> u32 {
        2
    }

    fn finish(&mut self) -> Result<()> {
        if self.next_cid != FIRST_CID {
            // Every collection ID below this number may be in use.
            self.batch.put(keys::NEXT_CID_KEY, encode_next_cid(self.next_cid));
        }
        self.write_batch()?;
        Ok(self.db.flush()?)
    }
}

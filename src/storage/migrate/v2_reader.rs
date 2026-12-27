//! The reader of storage format 2.
//!
//! It walks the header records in key order. A raw or inline value is
//! decoded from its header record. A per-element collection is read with a
//! second, bounded iterator over the collection's records, one record at a
//! time, so a collection of any size passes through in constant memory.
//! Everything is read through one snapshot.
//!
//! Keys that have expired by the reader's clock are skipped. A header that
//! does not decode goes to [`ExportSink::problem`]; damage found inside a
//! per-element collection, after its key was announced, ends the export with
//! an error that names the key.

use super::{show_key, Element, ExportSink, FormatReader, KeyInfo, Problem};
use crate::error::{DiskDBError, Result};
use crate::storage::v2::codec::decode_score;
use crate::storage::v2::elements::PartScan;
use crate::storage::v2::header::{Encoding, Header, PerElementBody, ValueType};
use crate::storage::v2::inline;
use crate::storage::v2::keys::{self, KeyClass, PART_MAIN};
use rocksdb::{ReadOptions, Snapshot, DB};

/// Reads a format-2 database.
pub struct V2Reader<'a> {
    db: &'a DB,
    now_ms: u64,
}

impl<'a> V2Reader<'a> {
    /// A reader for which a key is expired when its expiry time is at or
    /// before `now_ms`.
    pub fn new(db: &'a DB, now_ms: u64) -> V2Reader<'a> {
        V2Reader { db, now_ms }
    }
}

impl FormatReader for V2Reader<'_> {
    fn format_version(&self) -> u32 {
        2
    }

    fn export(&self, sink: &mut dyn ExportSink) -> Result<()> {
        let snapshot = self.db.snapshot();
        let mut options = ReadOptions::default();
        // This scan crosses every kind of record.
        options.set_total_order_seek(true);
        let mut iterator = snapshot.raw_iterator_opt(options);
        iterator.seek_to_first();
        while let (Some(key), Some(value)) = (iterator.key(), iterator.value()) {
            match keys::classify(key) {
                KeyClass::Header => self.export_key(&snapshot, key, value, sink)?,
                KeyClass::Element { .. } => {
                    // Elements are read from their headers. Step over them all.
                    iterator.seek(keys::DIRECTORY_PREFIX);
                    continue;
                }
                // The checker holds these against the headers; a reader has
                // no use for them. A graveyard record names elements that
                // no header owns any more.
                KeyClass::Marker | KeyClass::NextCid | KeyClass::Directory { .. } | KeyClass::Graveyard { .. } => {}
                KeyClass::Unknown => sink.problem(key, &Problem::ReservedKey)?,
            }
            iterator.next();
        }
        iterator.status()?;
        Ok(())
    }
}

fn damaged(key: &[u8], reason: impl std::fmt::Display) -> DiskDBError {
    DiskDBError::Database(format!("Corrupt or unsupported record for key {}: {}", show_key(key), reason))
}

impl V2Reader<'_> {
    fn export_key(&self, snapshot: &Snapshot<'_>, key: &[u8], record: &[u8], sink: &mut dyn ExportSink) -> Result<()> {
        let corrupt = |sink: &mut dyn ExportSink, reason: String| sink.problem(key, &Problem::Corrupt(reason));
        let header = match Header::decode(record) {
            Ok(header) => header,
            Err(error) => return corrupt(sink, error.to_string()),
        };
        if header.is_expired(self.now_ms) {
            return Ok(());
        }
        let mut info =
            KeyInfo { key, value_type: header.value_type, expiry_ms: header.expiry_ms, len: 1, stream_strict: false };

        if header.encoding == Encoding::PerElement {
            let body = match header.per_element() {
                Ok(Some(body)) => body,
                Ok(None) => return corrupt(sink, "the per-element header has no body".to_string()),
                Err(error) => return corrupt(sink, error.to_string()),
            };
            return match body {
                PerElementBody::List(list) => {
                    let len = list.tail.wrapping_sub(list.head);
                    if len > i64::MAX as u64 {
                        return corrupt(sink, "the list header's head and tail are not those of a list".to_string());
                    }
                    info.len = len;
                    sink.begin_key(&info)?;
                    self.elements(snapshot, key, list.cid, len, sink, |index, suffix, value| {
                        if suffix != list.head.wrapping_add(index).to_be_bytes() {
                            return Err("an item the list header counts is missing".to_string());
                        }
                        Ok(Element::ListItem(value))
                    })?;
                    sink.end_key()
                }
                PerElementBody::Counted(counted) => {
                    info.len = counted.count;
                    sink.begin_key(&info)?;
                    let value_type = header.value_type;
                    self.elements(snapshot, key, counted.cid, counted.count, sink, |_, suffix, value| match value_type {
                        ValueType::Set if value.is_empty() => Ok(Element::SetMember(suffix)),
                        ValueType::Set => Err("a set member's record has a value".to_string()),
                        ValueType::Hash => Ok(Element::HashField { field: suffix, value }),
                        _ => {
                            let score8 = <[u8; 8]>::try_from(value)
                                .map(u64::from_be_bytes)
                                .map_err(|_| "a sorted-set score is not eight bytes".to_string())?;
                            let score = decode_score(score8).ok_or("a sorted-set score is not a number")?;
                            Ok(Element::ZsetMember { member: suffix, score })
                        }
                    })?;
                    sink.end_key()
                }
                PerElementBody::Stream(stream) => {
                    info.len = stream.count;
                    info.stream_strict = true;
                    sink.begin_key(&info)?;
                    let mut scan = PartScan::in_snapshot(snapshot, stream.cid, PART_MAIN);
                    scan.first();
                    let mut read = 0u64;
                    let mut last: Option<(u64, u64)> = None;
                    while let Some((suffix, value)) = scan.current()? {
                        let id = <[u8; 16]>::try_from(suffix)
                            .map(|bytes| {
                                let (ms, seq) = bytes.split_at(8);
                                (
                                    u64::from_be_bytes(ms.try_into().unwrap_or_default()),
                                    u64::from_be_bytes(seq.try_into().unwrap_or_default()),
                                )
                            })
                            .map_err(|_| damaged(key, "a stream entry's key is not a 16-byte ID"))?;
                        if last.is_some_and(|last| id <= last) {
                            return Err(damaged(key, "stream IDs are not in strictly ascending order"));
                        }
                        last = Some(id);
                        let fields = inline::decode_fields(value).map_err(|error| damaged(key, error))?;
                        let text = format!("{}-{}", id.0, id.1);
                        read += 1;
                        if read > stream.count {
                            return Err(damaged(key, "the stream has more entries than its header counts"));
                        }
                        sink.element(&Element::StreamEntry { id: text.as_bytes(), fields: &fields })?;
                        scan.next();
                    }
                    if read != stream.count {
                        return Err(damaged(
                            key,
                            format!("the header counts {} entries but {} entry records exist", stream.count, read),
                        ));
                    }
                    sink.end_key()
                }
            };
        }

        // Raw and inline values: the whole value is in the record. Decode
        // it completely before announcing the key.
        let decoded = match header.value_type {
            ValueType::String => Ok(Inline::Scalar(header.body)),
            ValueType::Json => match std::str::from_utf8(header.body) {
                Ok(text) => serde_json::from_str::<serde::de::IgnoredAny>(text)
                    .map(|_| Inline::Scalar(header.body))
                    .map_err(|error| format!("the JSON text does not parse: {}", error)),
                Err(_) => Err("the JSON text is not valid UTF-8".to_string()),
            },
            ValueType::List => inline::decode_list(header.body).map(Inline::List).map_err(|e| e.to_string()),
            ValueType::Set => inline::decode_set(header.body).map(Inline::Set).map_err(|e| e.to_string()),
            ValueType::Hash => inline::decode_hash(header.body).map(Inline::Hash).map_err(|e| e.to_string()),
            ValueType::ZSet => match inline::decode_zset(header.body) {
                Ok(entries) if inline::zset_members_are_unique(&entries) => Ok(Inline::ZSet(entries)),
                Ok(_) => Err("a sorted-set member appears more than once".to_string()),
                Err(error) => Err(error.to_string()),
            },
            ValueType::Stream => {
                inline::decode_stream(header.body, header.freeform).map(Inline::Stream).map_err(|e| e.to_string())
            }
        };
        let decoded = match decoded {
            Ok(decoded) => decoded,
            Err(reason) => return corrupt(sink, reason),
        };
        info.stream_strict = header.value_type == ValueType::Stream && !header.freeform;
        info.len = decoded.len();
        sink.begin_key(&info)?;
        match &decoded {
            Inline::Scalar(bytes) => sink.element(&Element::Scalar(bytes))?,
            Inline::List(items) => {
                for item in items {
                    sink.element(&Element::ListItem(item))?;
                }
            }
            Inline::Set(members) => {
                for member in members {
                    sink.element(&Element::SetMember(member))?;
                }
            }
            Inline::Hash(pairs) => {
                for (field, value) in pairs {
                    sink.element(&Element::HashField { field, value })?;
                }
            }
            Inline::ZSet(entries) => {
                for (score8, member) in entries {
                    // `decode_zset` refused every score that is not a number.
                    let score = decode_score(*score8).ok_or_else(|| damaged(key, "a sorted-set score is not a number"))?;
                    sink.element(&Element::ZsetMember { member, score })?;
                }
            }
            Inline::Stream(entries) => {
                for entry in entries {
                    sink.element(&Element::StreamEntry { id: entry.id, fields: &entry.fields })?;
                }
            }
        }
        sink.end_key()
    }

    /// Deliver the `expected` records of part `00` of collection `cid`,
    /// each turned into an element by `element(index, suffix, value)`.
    fn elements<F>(
        &self,
        snapshot: &Snapshot<'_>,
        key: &[u8],
        cid: u64,
        expected: u64,
        sink: &mut dyn ExportSink,
        element: F,
    ) -> Result<()>
    where
        F: for<'e> Fn(u64, &'e [u8], &'e [u8]) -> std::result::Result<Element<'e>, String>,
    {
        let mut scan = PartScan::in_snapshot(snapshot, cid, PART_MAIN);
        scan.first();
        let mut read = 0u64;
        while let Some((suffix, value)) = scan.current()? {
            if read == expected {
                return Err(damaged(key, format!("the collection has more records than the {} its header counts", expected)));
            }
            let element = element(read, suffix, value).map_err(|reason| damaged(key, reason))?;
            sink.element(&element)?;
            read += 1;
            scan.next();
        }
        if read != expected {
            return Err(damaged(key, format!("the header counts {} elements but {} records exist", expected, read)));
        }
        Ok(())
    }
}

/// A decoded raw or inline value, borrowing from its record.
enum Inline<'a> {
    Scalar(&'a [u8]),
    List(Vec<&'a [u8]>),
    Set(Vec<&'a [u8]>),
    Hash(Vec<(&'a [u8], &'a [u8])>),
    ZSet(Vec<(u64, &'a [u8])>),
    Stream(Vec<inline::StreamEntryRef<'a>>),
}

impl Inline<'_> {
    fn len(&self) -> u64 {
        (match self {
            Inline::Scalar(_) => 1,
            Inline::List(items) | Inline::Set(items) => items.len(),
            Inline::Hash(pairs) => pairs.len(),
            Inline::ZSet(entries) => entries.len(),
            Inline::Stream(entries) => entries.len(),
        }) as u64
    }
}

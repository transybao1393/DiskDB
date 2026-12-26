//! The reader of storage format 1: one RocksDB entry per key, holding
//! `bincode::serialize(&DataType)`.
//!
//! The value is decoded by hand, straight from the bytes RocksDB returns,
//! and its elements are handed on one at a time. No `HashMap`, `HashSet` or
//! `Vec` of the collection is built: the only copy of a value in memory is
//! the one RocksDB holds.
//!
//! The layout (bincode 1.3 with its default options: fixed-width
//! little-endian integers, trailing bytes tolerated):
//!
//! | Part | Encoding |
//! |---|---|
//! | variant | `u32`: 0 string, 1 list, 2 set, 3 hash, 4 sorted set, 5 JSON, 6 stream |
//! | string | `u64` length, then UTF-8 bytes |
//! | list, set | `u64` count, then strings |
//! | hash | `u64` count, then (field, value) strings |
//! | sorted set | `u64` count, then (member string, `f64`) |
//! | JSON | a string holding the JSON text |
//! | stream | `u64` count, then entries: ID string, `u64` seconds and `u32` nanoseconds since the Unix epoch, a hash of fields |
//!
//! Every value is checked in full before any of it is exported, so a value
//! that does not decode is reported through [`ExportSink::problem`] and
//! nothing of it reaches the sink. A value decodes here exactly when
//! `bincode::deserialize::<DataType>` accepts it (the golden tests hold the
//! two against each other), with one exception: a set, hash or sorted set
//! that names a member twice, which bincode folds into one and which no
//! format-1 writer produces, is passed on as it is and stopped later by the
//! writer or by the verification of the destination.

use super::{Element, ExportSink, FormatReader, KeyInfo, Problem};
use crate::error::{DiskDBError, Result};
use crate::storage::format::{is_reserved_key, FORMAT_MARKER_KEY};
use crate::storage::v2::codec::strict_stream_id;
use crate::storage::v2::header::ValueType;
use rocksdb::{ReadOptions, DB};
use std::time::{Duration, UNIX_EPOCH};

/// Reads a format-1 database.
pub struct V1Reader<'a> {
    db: &'a DB,
}

impl<'a> V1Reader<'a> {
    pub fn new(db: &'a DB) -> V1Reader<'a> {
        V1Reader { db }
    }
}

impl FormatReader for V1Reader<'_> {
    fn format_version(&self) -> u32 {
        1
    }

    fn export(&self, sink: &mut dyn ExportSink) -> Result<()> {
        let snapshot = self.db.snapshot();
        let mut options = ReadOptions::default();
        options.set_total_order_seek(true);
        let mut iterator = snapshot.raw_iterator_opt(options);
        iterator.seek_to_first();
        while let (Some(key), Some(value)) = (iterator.key(), iterator.value()) {
            if key == FORMAT_MARKER_KEY {
                // The one reserved record a format-1 database has.
            } else if is_reserved_key(key) {
                sink.problem(key, &Problem::ReservedKey)?;
            } else {
                export_value(key, value, sink)?;
            }
            iterator.next();
        }
        iterator.status()?;
        Ok(())
    }
}

/// Export one format-1 key from its stored bytes. A value that does not
/// decode goes to [`ExportSink::problem`] and nothing else is delivered for
/// the key.
pub fn export_value(key: &[u8], value: &[u8], sink: &mut dyn ExportSink) -> Result<()> {
    if std::str::from_utf8(key).is_err() {
        return sink.problem(key, &Problem::Corrupt("the key is not valid UTF-8".to_string()));
    }
    // First pass: check everything and learn what a second pass will emit.
    let shape = match walk(value, None) {
        Ok(shape) => shape,
        Err(Walk::Corrupt(reason)) => return sink.problem(key, &Problem::Corrupt(reason)),
        Err(Walk::Sink(error)) => return Err(error),
    };
    sink.begin_key(&KeyInfo {
        key,
        value_type: shape.value_type,
        expiry_ms: None,
        len: shape.len,
        stream_strict: shape.stream_strict,
    })?;
    match walk(value, Some(sink)) {
        Ok(_) => {}
        Err(Walk::Sink(error)) => return Err(error),
        // The first pass accepted these very bytes.
        Err(Walk::Corrupt(reason)) => {
            return Err(DiskDBError::Database(format!("Format-1 value changed while it was read: {}", reason)))
        }
    }
    sink.end_key()
}

/// What the first pass over a value found.
struct Shape {
    value_type: ValueType,
    /// Number of elements a pass with a sink delivers.
    len: u64,
    stream_strict: bool,
}

enum Walk {
    /// The bytes are not a format-1 value.
    Corrupt(String),
    /// The sink refused an element.
    Sink(DiskDBError),
}

impl From<DiskDBError> for Walk {
    fn from(error: DiskDBError) -> Walk {
        Walk::Sink(error)
    }
}

fn corrupt<T>(reason: impl Into<String>) -> std::result::Result<T, Walk> {
    Err(Walk::Corrupt(reason.into()))
}

/// A cursor over bincode bytes.
struct Bin<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Bin<'a> {
    fn take(&mut self, len: usize, what: &str) -> std::result::Result<&'a [u8], Walk> {
        if len > self.buf.len() - self.pos {
            return corrupt(format!("the value ends inside {} (at byte {})", what, self.pos));
        }
        let bytes = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(bytes)
    }

    fn u32(&mut self, what: &str) -> std::result::Result<u32, Walk> {
        let bytes = self.take(4, what)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self, what: &str) -> std::result::Result<u64, Walk> {
        let bytes = self.take(8, what)?;
        let mut word = [0u8; 8];
        word.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(word))
    }

    /// A string: its bytes, checked to be UTF-8 as bincode checks them.
    fn string(&mut self, what: &str) -> std::result::Result<&'a [u8], Walk> {
        let at = self.pos;
        let len = self.u64(what)?;
        if len > (self.buf.len() - self.pos) as u64 {
            return corrupt(format!("{} is longer than the rest of the value (at byte {})", what, at));
        }
        let bytes = self.take(len as usize, what)?;
        if std::str::from_utf8(bytes).is_err() {
            return corrupt(format!("{} is not valid UTF-8 (at byte {})", what, at));
        }
        Ok(bytes)
    }
}

/// Decode `value`. Without a sink this only checks; with one it delivers
/// every element. Both passes read the same bytes the same way.
fn walk(value: &[u8], mut sink: Option<&mut dyn ExportSink>) -> std::result::Result<Shape, Walk> {
    let mut bin = Bin { buf: value, pos: 0 };
    let mut emit = |element: Element<'_>| -> std::result::Result<(), Walk> {
        match sink.as_mut() {
            Some(sink) => Ok(sink.element(&element)?),
            None => Ok(()),
        }
    };
    let tag = bin.u32("the type tag")?;
    let mut shape = Shape { value_type: ValueType::String, len: 1, stream_strict: false };
    match tag {
        0 => emit(Element::Scalar(bin.string("the string")?))?,
        5 => {
            shape.value_type = ValueType::Json;
            let text = bin.string("the JSON text")?;
            // The format-1 engine parses the text when it reads the value.
            // `IgnoredAny` runs the same parser without building the tree.
            let text_str = std::str::from_utf8(text).unwrap_or_default();
            if let Err(error) = serde_json::from_str::<serde::de::IgnoredAny>(text_str) {
                return corrupt(format!("the JSON text does not parse: {}", error));
            }
            emit(Element::Scalar(text))?;
        }
        1 | 2 => {
            shape.value_type = if tag == 1 { ValueType::List } else { ValueType::Set };
            shape.len = bin.u64("the entry count")?;
            for _ in 0..shape.len {
                let item = bin.string(if tag == 1 { "a list item" } else { "a set member" })?;
                emit(if tag == 1 { Element::ListItem(item) } else { Element::SetMember(item) })?;
            }
        }
        3 => {
            shape.value_type = ValueType::Hash;
            shape.len = bin.u64("the entry count")?;
            for _ in 0..shape.len {
                let field = bin.string("a hash field")?;
                let value = bin.string("a hash value")?;
                emit(Element::HashField { field, value })?;
            }
        }
        4 => {
            shape.value_type = ValueType::ZSet;
            shape.len = bin.u64("the entry count")?;
            for _ in 0..shape.len {
                let member = bin.string("a sorted-set member")?;
                let score = f64::from_bits(bin.u64("a score")?);
                emit(Element::ZsetMember { member, score })?;
            }
        }
        6 => {
            shape.value_type = ValueType::Stream;
            shape.len = bin.u64("the entry count")?;
            shape.stream_strict = true;
            let mut last = None;
            let mut fields: Vec<(&[u8], &[u8])> = Vec::new();
            for _ in 0..shape.len {
                let id = bin.string("a stream ID")?;
                match strict_stream_id(id) {
                    Some(parsed) if last.is_none_or(|last| parsed > last) => last = Some(parsed),
                    _ => shape.stream_strict = false,
                }
                let at = bin.pos;
                let seconds = bin.u64("an entry's time")?;
                let nanos = bin.u32("an entry's time")?;
                if !is_a_system_time(seconds, nanos) {
                    return corrupt(format!("an entry's time is out of range (at byte {})", at));
                }
                let field_count = bin.u64("an entry's field count")?;
                fields.clear();
                for _ in 0..field_count {
                    let field = bin.string("a stream field")?;
                    let value = bin.string("a stream value")?;
                    fields.push((field, value));
                }
                emit(Element::StreamEntry { id, fields: &fields })?;
            }
        }
        other => return corrupt(format!("unknown type tag {}", other)),
    }
    Ok(shape)
}

/// True if serde accepts these numbers as a `SystemTime`: the nanoseconds
/// carry into the seconds without overflow and the time exists on this
/// platform.
fn is_a_system_time(seconds: u64, nanos: u32) -> bool {
    const NANOS_PER_SECOND: u32 = 1_000_000_000;
    match seconds.checked_add(u64::from(nanos / NANOS_PER_SECOND)) {
        Some(seconds) => UNIX_EPOCH.checked_add(Duration::new(seconds, nanos % NANOS_PER_SECOND)).is_some(),
        None => false,
    }
}

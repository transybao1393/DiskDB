//! The writer of storage format 1.
//!
//! A format-1 value is one bincode value per key, so it cannot be written a
//! piece at a time: [`V1Encoder`] appends each element to one buffer, with
//! the element count from [`KeyInfo::len`] written first, and the finished
//! buffer is one `put`. The size of that buffer is what bounds the memory of
//! a migration to format 1, and [`V1Encoder`] refuses to let it pass its
//! limit. A migration finds every key that would pass it (and every key
//! format 1 cannot represent at all) before it writes anything, with
//! [`RefusalChecker`](super::refuse::RefusalChecker); the refusals here are
//! the same rules applied a second time, as errors.

use super::{show_key, Element, ExportSink, FormatWriter, KeyInfo};
use crate::error::{DiskDBError, Result};
use crate::storage::v2::codec::strict_stream_id;
use crate::storage::v2::header::ValueType;
use rocksdb::{WriteBatch, WriteOptions, DB};
use std::time::{Duration, UNIX_EPOCH};

/// The default of the largest value a migration writes to format 1.
pub const DEFAULT_MAX_V1_VALUE_BYTES: u64 = 256 * 1024 * 1024;

/// The bincode variant number of a type.
pub(crate) fn variant(value_type: ValueType) -> u32 {
    match value_type {
        ValueType::String => 0,
        ValueType::List => 1,
        ValueType::Set => 2,
        ValueType::Hash => 3,
        ValueType::ZSet => 4,
        ValueType::Json => 5,
        ValueType::Stream => 6,
    }
}

/// The seconds and nanoseconds format 1 stores as a stream entry's time:
/// the millisecond half of a canonical ID, and zero for any other ID. The
/// same rule as `Storage::get` on a format-2 stream.
pub(crate) fn entry_time(id: &[u8]) -> (u64, u32) {
    match strict_stream_id(id) {
        Some(id) if UNIX_EPOCH.checked_add(Duration::from_millis(id.ms)).is_some() => {
            (id.ms / 1000, (id.ms % 1000) as u32 * 1_000_000)
        }
        _ => (0, 0),
    }
}

/// Builds the format-1 value of one key at a time.
pub struct V1Encoder {
    max_value_bytes: u64,
    key: Vec<u8>,
    value: Vec<u8>,
    value_type: Option<ValueType>,
    expected: u64,
    received: u64,
}

impl V1Encoder {
    pub fn new(max_value_bytes: u64) -> V1Encoder {
        V1Encoder { max_value_bytes, key: Vec::new(), value: Vec::new(), value_type: None, expected: 0, received: 0 }
    }

    /// The key most recently begun.
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    /// The value built for the key most recently ended.
    pub fn value(&self) -> &[u8] {
        &self.value
    }

    /// Give back the buffer if the last value made it large. The value is
    /// gone after this.
    fn release_large_buffer(&mut self) {
        if self.value.capacity() > BATCH_BYTES {
            self.value = Vec::new();
        }
    }

    fn error(&self, reason: &str) -> DiskDBError {
        DiskDBError::Database(format!("Cannot write key {} in storage format 1: {}", show_key(&self.key), reason))
    }

    fn string(&mut self, bytes: &[u8], what: &str) -> Result<()> {
        if std::str::from_utf8(bytes).is_err() {
            return Err(self.error(&format!("{} is not valid UTF-8", what)));
        }
        self.value.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        self.value.extend_from_slice(bytes);
        Ok(())
    }
}

impl ExportSink for V1Encoder {
    fn begin_key(&mut self, info: &KeyInfo<'_>) -> Result<()> {
        self.key.clear();
        self.key.extend_from_slice(info.key);
        self.value.clear();
        self.value_type = Some(info.value_type);
        self.expected = info.len;
        self.received = 0;
        if std::str::from_utf8(info.key).is_err() {
            return Err(self.error("the key is not valid UTF-8"));
        }
        if info.key.first() == Some(&0) {
            return Err(self.error("the key starts with a NUL byte"));
        }
        if info.expiry_ms.is_some() {
            return Err(self.error("the key has an expiry time"));
        }
        self.value.extend_from_slice(&variant(info.value_type).to_le_bytes());
        match info.value_type {
            ValueType::String | ValueType::Json => {
                if info.len != 1 {
                    return Err(self.error("a string or JSON value is exactly one element"));
                }
            }
            _ => self.value.extend_from_slice(&info.len.to_le_bytes()),
        }
        Ok(())
    }

    fn element(&mut self, element: &Element<'_>) -> Result<()> {
        let value_type = self.value_type.ok_or_else(|| self.error("an element arrived outside a key"))?;
        self.received += 1;
        match (value_type, element) {
            (ValueType::String, Element::Scalar(bytes)) => self.string(bytes, "the value")?,
            (ValueType::Json, Element::Scalar(bytes)) => {
                self.string(bytes, "the JSON text")?;
                let text = std::str::from_utf8(bytes).unwrap_or_default();
                if let Err(error) = serde_json::from_str::<serde::de::IgnoredAny>(text) {
                    return Err(self.error(&format!("the JSON text does not parse: {}", error)));
                }
            }
            (ValueType::List, Element::ListItem(bytes)) => self.string(bytes, "an item")?,
            (ValueType::Set, Element::SetMember(bytes)) => self.string(bytes, "a member")?,
            (ValueType::Hash, Element::HashField { field, value }) => {
                self.string(field, "a field")?;
                self.string(value, "a value")?;
            }
            (ValueType::ZSet, Element::ZsetMember { member, score }) => {
                self.string(member, "a member")?;
                self.value.extend_from_slice(&score.to_bits().to_le_bytes());
            }
            (ValueType::Stream, Element::StreamEntry { id, fields }) => {
                self.string(id, "an entry ID")?;
                let (seconds, nanos) = entry_time(id);
                self.value.extend_from_slice(&seconds.to_le_bytes());
                self.value.extend_from_slice(&nanos.to_le_bytes());
                self.value.extend_from_slice(&(fields.len() as u64).to_le_bytes());
                for (field, value) in fields.iter() {
                    self.string(field, "an entry field")?;
                    self.string(value, "an entry value")?;
                }
            }
            _ => return Err(self.error("an element is not of the key's type")),
        }
        if self.value.len() as u64 > self.max_value_bytes {
            let error = self.error(&format!("its value would be larger than {} bytes", self.max_value_bytes));
            // Give the memory back at once.
            self.value = Vec::new();
            return Err(error);
        }
        Ok(())
    }

    fn end_key(&mut self) -> Result<()> {
        if self.received != self.expected {
            return Err(self.error(&format!(
                "the reader announced {} elements and delivered {}",
                self.expected, self.received
            )));
        }
        self.value_type = None;
        Ok(())
    }
}

/// Puts are gathered into batches of about this many bytes.
const BATCH_BYTES: usize = 4 * 1024 * 1024;
const BATCH_PUTS: usize = 1000;

/// Writes a format-1 database: one `put` per key.
pub struct V1Writer<'a> {
    db: &'a DB,
    encoder: V1Encoder,
    batch: WriteBatch,
}

impl<'a> V1Writer<'a> {
    /// A writer into `db`, which must be a new, private database. Its
    /// writes skip the write-ahead log; [`FormatWriter::finish`] flushes
    /// them to table files.
    pub fn new(db: &'a DB, max_value_bytes: u64) -> V1Writer<'a> {
        V1Writer { db, encoder: V1Encoder::new(max_value_bytes), batch: WriteBatch::default() }
    }

    fn write_batch(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.batch);
        Ok(self.db.write_opt(batch, &unlogged())?)
    }
}

/// Write options for a destination that is discarded unless it is finished.
pub(crate) fn unlogged() -> WriteOptions {
    let mut options = WriteOptions::default();
    options.disable_wal(true);
    options
}

impl ExportSink for V1Writer<'_> {
    fn begin_key(&mut self, info: &KeyInfo<'_>) -> Result<()> {
        self.encoder.begin_key(info)
    }

    fn element(&mut self, element: &Element<'_>) -> Result<()> {
        self.encoder.element(element)
    }

    fn end_key(&mut self) -> Result<()> {
        self.encoder.end_key()?;
        self.batch.put(self.encoder.key(), self.encoder.value());
        // A large value is in memory twice now, and writing the batch
        // copies it once more: let go of the first copy before that.
        self.encoder.release_large_buffer();
        if self.batch.len() >= BATCH_PUTS || self.batch.size_in_bytes() >= BATCH_BYTES {
            self.write_batch()?;
        }
        Ok(())
    }
}

impl FormatWriter for V1Writer<'_> {
    fn format_version(&self) -> u32 {
        1
    }

    fn finish(&mut self) -> Result<()> {
        self.write_batch()?;
        Ok(self.db.flush()?)
    }
}

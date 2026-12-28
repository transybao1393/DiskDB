//! Stream commands: `XADD`, `XRANGE`, `XREVRANGE`, `XLEN`.
//!
//! Entries are stored in the order they were added. `XADD` only appends an
//! ID greater than the stream's last one, in canonical `<ms>-<seq>` text, so
//! stored order is ID order.
//!
//! A stream with the `FREEFORM` flag is the exception. No command sets the
//! flag; it marks a stream brought in from older data whose IDs may be any
//! text in any order. Such a stream follows the legacy rules of
//! [`DataType::xrange`](crate::data_types::DataType::xrange): its last ID is
//! the greatest ID that parses, and `XRANGE` puts entries whose ID does not
//! parse first and returns them only for `- +`.
//!
//! | Encoding | Layout |
//! |---|---|
//! | inline | the header's body holds every entry: its ID as text, then its fields in the order they were written |
//! | per-element | the header's body is `cid, count, last ID`; each entry is the record `00 01 cid 00 ms seq` (both halves of the ID as 8 big-endian bytes) whose value is the entry's fields, encoded as in the inline form |
//!
//! Per-element entries sort by ID, so `XRANGE` seeks to its lower bound and
//! reads on until the upper bound or `COUNT` (`XREVRANGE` seeks to the
//! upper bound and reads back); `XADD` reads only the header,
//! which holds the last ID, and `XLEN` is the header's count.
//!
//! A `FREEFORM` stream is never stored per element, whatever its size: its
//! IDs need not have the binary form the element keys are made of.

use super::changes::Changes;
use super::check::ElementChecker;
use super::codec::{put_varint, strict_stream_id, varint_len};
use super::header::{begin_record, per_element_record, Encoding, Header, PerElementBody, StreamBody, ValueType};
use super::keys::PART_MAIN;
use super::{bulk, inline, keys, text, write_outcome, Change, Outcome, State, Stored, V2Engine};
use crate::data_types::{parse_stream_range, DataType, StreamEntry, StreamId, XAddId};
use crate::error::Result;
use crate::protocol::Response;
use std::time::{Duration, UNIX_EPOCH};

/// The ID an entry is ordered by, if its stored text is one. The rule of
/// format 1: `<ms>-<seq>` or `<ms>` alone.
fn ordering_id(stored: &[u8]) -> Option<StreamId> {
    StreamId::parse(std::str::from_utf8(stored).ok()?, 0)
}

const ID_LEN: usize = 16;

fn stream_header(expiry_ms: Option<u64>, cid: u64, count: u64, last: StreamId) -> Vec<u8> {
    let body = StreamBody { cid, count, last_ms: last.ms, last_seq: last.seq };
    per_element_record(ValueType::Stream, expiry_ms, &PerElementBody::Stream(body))
}

/// The suffix of an entry's record: both halves of its ID, big-endian.
fn id_suffix(id: StreamId) -> [u8; ID_LEN] {
    let mut suffix = [0; ID_LEN];
    suffix[..8].copy_from_slice(&id.ms.to_be_bytes());
    suffix[8..].copy_from_slice(&id.seq.to_be_bytes());
    suffix
}

/// The ID in the suffix of an entry's record, or the reason it is not one.
fn suffix_id(suffix: &[u8]) -> std::result::Result<StreamId, &'static str> {
    let bytes: &[u8; ID_LEN] = suffix.try_into().map_err(|_| "a stream entry's key is not a 16-byte ID")?;
    let (ms, seq) = bytes.split_at(8);
    Ok(StreamId {
        ms: u64::from_be_bytes(ms.try_into().expect("8 of 16 bytes")),
        seq: u64::from_be_bytes(seq.try_into().expect("8 of 16 bytes")),
    })
}

/// The value of an entry's record: its fields, in the order written.
fn entry_value<'a, I>(fields: I) -> Vec<u8>
where
    I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
    I::IntoIter: ExactSizeIterator,
{
    let mut value = Vec::new();
    inline::encode_fields(&mut value, fields);
    value
}

impl V2Engine {
    /// Add to `changes` the records that make the stream at `key` the one
    /// that `record`, a complete inline header record holding `count`
    /// entries, describes: that record itself, or, above the thresholds, a
    /// per-element header, its directory record and one record per entry.
    /// A `FREEFORM` stream is stored inline at any size. `changes` must
    /// already hold the removal of whatever the stream replaces.
    fn store_stream(&self, changes: &mut Changes, key: &str, record: &[u8], count: usize) -> Result<()> {
        let header = Header::decode(record).map_err(|e| keys::corrupt(key, e))?;
        if header.freeform || self.fits_inline(count, record.len()) {
            changes.put_header(key, record);
            return Ok(());
        }
        // Without FREEFORM every ID is canonical and above the one before.
        let entries = inline::decode_stream(header.body, false).map_err(|e| keys::corrupt(key, e))?;
        let ids: Vec<StreamId> = entries
            .iter()
            .map(|entry| strict_stream_id(entry.id).ok_or_else(|| keys::corrupt_content(key, "a stream ID is not in canonical form")))
            .collect::<Result<Vec<StreamId>>>()?;
        let Some(last) = ids.last().copied() else {
            // No entries: `fits_inline` keeps an empty collection inline.
            changes.put_header(key, record);
            return Ok(());
        };
        let cid = self.new_collection(changes, key)?;
        changes.put_header(key, &stream_header(header.expiry_ms, cid, entries.len() as u64, last));
        for (id, entry) in ids.into_iter().zip(&entries) {
            changes.put_element(cid, PART_MAIN, &id_suffix(id), &entry_value(entry.fields.iter().copied()));
        }
        Ok(())
    }

    pub(super) fn xadd(&self, key: &str, id: &str, fields: Vec<(String, String)>, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (stored, stale) = state.stored_for_write::<StreamBody>(key, ValueType::Stream)?;

        // The stream's last ID, and its entries still encoded.
        let (count, old_entries, last, freeform, expiry_ms) = match stored {
            Some(Stored::PerElement { body, expiry_ms }) => {
                // The header holds the last ID: nothing else is read, and
                // one entry and the header are written.
                let last = StreamId { ms: body.last_ms, seq: body.last_seq };
                let new_id = match XAddId::parse(id).and_then(|id| id.resolve(last, now)) {
                    Ok(id) => id,
                    Err(message) => return Ok(Outcome::reply(Response::Error(message))),
                };
                let value = entry_value(fields.iter().map(|(field, value)| (field.as_bytes(), value.as_bytes())));
                let mut changes = Changes::new();
                changes.put_element(body.cid, PART_MAIN, &id_suffix(new_id), &value);
                changes.put_header(key, &stream_header(expiry_ms, body.cid, body.count.saturating_add(1), new_id));
                return Ok(changes.into_outcome(Response::String(Some(new_id.to_string()))));
            }
            Some(Stored::Inline(existing)) => {
                let entries = inline::decode_stream(existing.body, existing.freeform).map_err(|e| keys::corrupt(key, e))?;
                let last = if existing.freeform {
                    entries.iter().filter_map(|entry| ordering_id(entry.id)).max()
                } else {
                    entries.last().and_then(|entry| ordering_id(entry.id))
                };
                let count = entries.len();
                (
                    count,
                    &existing.body[varint_len(count as u64)..],
                    last.unwrap_or(StreamId::MIN),
                    existing.freeform,
                    existing.expiry_ms,
                )
            }
            None => (0, &[][..], StreamId::MIN, false, None),
        };

        // The executor has already refused an ID that does not parse.
        let new_id = match XAddId::parse(id).and_then(|id| id.resolve(last, now)) {
            Ok(id) => id.to_string(),
            Err(message) => return Ok(write_outcome(key, stale, Response::Error(message), Change::None)),
        };

        // The fields are stored as given: in that order, repeats included.
        let mut record = begin_record(ValueType::Stream, Encoding::Inline, freeform, expiry_ms, old_entries.len() + 64);
        put_varint(&mut record, count as u64 + 1);
        record.extend_from_slice(old_entries);
        inline::put_stream_entry(
            &mut record,
            new_id.as_bytes(),
            fields.iter().map(|(field, value)| (field.as_bytes(), value.as_bytes())),
        );
        let mut changes = Changes::replacing(key, stale);
        self.store_stream(&mut changes, key, &record, count + 1)?;
        Ok(changes.into_outcome(Response::String(Some(new_id))))
    }

    /// `XRANGE`, and with `rev` `XREVRANGE`: the same entries from the
    /// greatest ID down, so that `COUNT` keeps the last ones. With `nested`
    /// false the reply is one flat array: an ID, its fields and values,
    /// the next ID. With `nested` true it is Redis's shape: one
    /// `[id, [field, value, ...]]` array per entry.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn xrange(
        &self,
        key: &str,
        start: &str,
        end: &str,
        count: Option<usize>,
        nested: bool,
        rev: bool,
        now: u64,
    ) -> Result<Outcome> {
        /// Add one entry to the reply in the shape asked for.
        fn push_entry(reply: &mut Vec<Response>, nested: bool, id: Response, mut fields: Vec<Response>) {
            if nested {
                reply.push(Response::Array(vec![id, Response::Array(fields)]));
            } else {
                reply.push(id);
                reply.append(&mut fields);
            }
        }
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let Some(stored) = state.stored::<StreamBody>(key, ValueType::Stream)? else {
            return Ok(Outcome::reply(Response::Array(Vec::new())));
        };
        let (lower, upper) = match parse_stream_range(start, end) {
            Ok(bounds) => bounds,
            Err(message) => return Ok(Outcome::reply(Response::Error(message))),
        };
        let existing = match stored {
            Stored::Inline(existing) => existing,
            Stored::PerElement { body, .. } => {
                // One seek to the lower bound, then only the entries asked
                // for. The iterator is a consistent view of the entries, and
                // nothing of the header but the collection ID is used.
                let mut reply = Vec::new();
                let mut wanted = count.unwrap_or(usize::MAX);
                let mut scan = self.scan(body.cid, PART_MAIN);
                if lower <= upper && wanted > 0 {
                    if rev {
                        scan.seek_for_prev(&id_suffix(upper));
                    } else {
                        scan.seek(&id_suffix(lower));
                    }
                }
                while wanted > 0 && lower <= upper {
                    let Some((suffix, value)) = scan.current()? else {
                        break;
                    };
                    let id = suffix_id(suffix).map_err(|reason| keys::corrupt_content(key, reason))?;
                    if id > upper || id < lower {
                        break;
                    }
                    let fields = inline::decode_fields(value).map_err(|e| keys::corrupt(key, e))?;
                    let mut texts = Vec::with_capacity(fields.len() * 2);
                    for (field, value) in fields {
                        texts.push(bulk(key, field)?);
                        texts.push(bulk(key, value)?);
                    }
                    push_entry(&mut reply, nested, Response::String(Some(id.to_string())), texts);
                    wanted -= 1;
                    if rev {
                        scan.prev();
                    } else {
                        scan.next();
                    }
                }
                return Ok(Outcome::reply(Response::Array(reply)));
            }
        };
        let whole_stream = start == "-" && end == "+";

        let entries = inline::decode_stream(existing.body, existing.freeform).map_err(|e| keys::corrupt(key, e))?;
        let mut ordered: Vec<(Option<StreamId>, &inline::StreamEntryRef<'_>)> =
            entries.iter().map(|entry| (ordering_id(entry.id), entry)).collect();
        if existing.freeform {
            // `None` sorts before every `Some`, and the sort is stable.
            ordered.sort_by_key(|(id, _)| *id);
        }

        let mut reply = Vec::new();
        let mut selected: Vec<_> = ordered
            .into_iter()
            .filter(|(id, _)| match id {
                Some(id) => *id >= lower && *id <= upper,
                None => whole_stream,
            })
            .collect();
        if rev {
            selected.reverse();
        }
        for (_, entry) in selected.into_iter().take(count.unwrap_or(usize::MAX)) {
            let mut texts = Vec::with_capacity(entry.fields.len() * 2);
            for (field, value) in &entry.fields {
                texts.push(bulk(key, field)?);
                texts.push(bulk(key, value)?);
            }
            push_entry(&mut reply, nested, bulk(key, entry.id)?, texts);
        }
        Ok(Outcome::reply(Response::Array(reply)))
    }

    pub(super) fn xlen(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let count = match state.stored::<StreamBody>(key, ValueType::Stream)? {
            None => 0,
            Some(Stored::Inline(existing)) => {
                inline::decode_stream(existing.body, existing.freeform).map_err(|e| keys::corrupt(key, e))?.len() as u64
            }
            // The header's count is exact; nothing is scanned.
            Some(Stored::PerElement { body, .. }) => body.count,
        };
        Ok(Outcome::reply(Response::Integer(count as i64)))
    }

    /// `Storage::get` on a stream: the whole value under `header`.
    pub(super) fn whole_stream(&self, key: &str, header: &Header<'_>) -> Result<DataType> {
        // Format 2 does not store the time an entry was added. The
        // millisecond half of a canonical ID stands in for it.
        let time_of = |id: Option<StreamId>| {
            id.and_then(|id| UNIX_EPOCH.checked_add(Duration::from_millis(id.ms))).unwrap_or(UNIX_EPOCH)
        };
        match header.per_element().map_err(|e| keys::corrupt(key, e))? {
            None => {}
            Some(PerElementBody::Stream(body)) => {
                let mut stream = Vec::new();
                let mut scan = self.scan(body.cid, PART_MAIN);
                scan.first();
                while let Some((suffix, value)) = scan.current()? {
                    let id = suffix_id(suffix).map_err(|reason| keys::corrupt_content(key, reason))?;
                    let mut fields = Vec::new();
                    for (field, value) in inline::decode_fields(value).map_err(|e| keys::corrupt(key, e))? {
                        fields.push((text(key, field)?, text(key, value)?));
                    }
                    stream.push(StreamEntry { id: id.to_string(), timestamp: time_of(Some(id)), fields });
                    scan.next();
                }
                return Ok(DataType::Stream(stream));
            }
            Some(_) => return Err(keys::corrupt_content(key, "the per-element body is not the one its type has")),
        }
        let entries = inline::decode_stream(header.body, header.freeform).map_err(|e| keys::corrupt(key, e))?;
        let mut stream = Vec::with_capacity(entries.len());
        for entry in entries {
            let timestamp = time_of(strict_stream_id(entry.id));
            let mut fields = Vec::with_capacity(entry.fields.len());
            for (field, value) in entry.fields {
                fields.push((text(key, field)?, text(key, value)?));
            }
            stream.push(StreamEntry { id: text(key, entry.id)?, timestamp, fields });
        }
        Ok(DataType::Stream(stream))
    }

    /// `Storage::set` with a stream: add to `changes` the records that make
    /// `entries` the value at `key`, inline or per-element by the thresholds
    /// (always inline if the IDs make it a `FREEFORM` stream). `changes`
    /// already holds the removal of whatever the stream replaces.
    pub(super) fn store_whole_stream(&self, changes: &mut Changes, key: &str, entries: &[StreamEntry]) -> Result<()> {
        // FREEFORM unless every ID is strict-canonical and greater than the
        // one before it.
        let mut last = None;
        let mut freeform = false;
        for entry in entries {
            match strict_stream_id(entry.id.as_bytes()) {
                Some(id) if last.is_none_or(|last| id > last) => last = Some(id),
                _ => {
                    freeform = true;
                    break;
                }
            }
        }
        let mut record = begin_record(ValueType::Stream, Encoding::Inline, freeform, None, 0);
        put_varint(&mut record, entries.len() as u64);
        for entry in entries {
            inline::put_stream_entry(
                &mut record,
                entry.id.as_bytes(),
                entry.fields.iter().map(|(field, value)| (field.as_bytes(), value.as_bytes())),
            );
        }
        self.store_stream(changes, key, &record, entries.len())
    }
}

/// Checks the element records of a per-element stream: every record is an
/// entry in part `00` whose key is a 16-byte ID and whose value decodes as
/// fields, the IDs strictly increase, there are as many entries as the
/// header says, and no entry has an ID above the header's last ID. (The
/// header's last ID may be above the greatest entry: that is what it will
/// look like once entries can be removed. No command removes one today, so
/// a stream written by this build always has them equal.)
pub(super) struct StreamChecker {
    expected: u64,
    header_last: StreamId,
    found: u64,
    previous: Option<StreamId>,
}

pub(super) fn element_checker(body: &PerElementBody) -> Option<Box<dyn ElementChecker>> {
    match body {
        PerElementBody::Stream(body) => Some(Box::new(StreamChecker {
            expected: body.count,
            header_last: StreamId { ms: body.last_ms, seq: body.last_seq },
            found: 0,
            previous: None,
        })),
        _ => None,
    }
}

impl ElementChecker for StreamChecker {
    fn element(&mut self, part: u8, suffix: &[u8], value: &[u8], problems: &mut Vec<String>) {
        if part != PART_MAIN {
            problems.push(format!("a record in part {:#04x}, which a stream does not have (suffix {:02x?})", part, suffix));
            return;
        }
        self.found += 1;
        match suffix_id(suffix) {
            Ok(id) => {
                if self.previous.is_some_and(|previous| id <= previous) {
                    problems.push(format!("entry {} does not have a greater ID than the entry before it", id));
                }
                self.previous = Some(self.previous.map_or(id, |previous| previous.max(id)));
            }
            Err(reason) => problems.push(format!("entry key {:02x?}: {}", suffix, reason)),
        }
        if let Err(e) = inline::decode_fields(value) {
            problems.push(format!("the fields of entry {:02x?} do not decode: {}", suffix, e));
        }
    }

    fn finish(&mut self, problems: &mut Vec<String>) {
        if self.found != self.expected {
            problems.push(format!("the header counts {} entries but {} entry records exist", self.expected, self.found));
        }
        if let Some(greatest) = self.previous {
            if greatest > self.header_last {
                problems.push(format!(
                    "the header's last ID is {} but the stream holds the greater ID {}",
                    self.header_last, greatest
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::SyncMode;
    use crate::protocol::{Request, Response};
    use crate::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
    use tempfile::TempDir;

    /// Run `line` on a format-2 database and return its reply and the
    /// number of operations in the one batch it wrote (0 for no batch).
    async fn run(storage: &RocksDBStorage, line: &str) -> (Response, usize) {
        let engine = storage.v2_engine().expect("a format-2 database");
        let outcome = engine.plan(Request::parse(line).unwrap(), 100).unwrap();
        let operations = outcome.batch.as_ref().map_or(0, |batch| batch.len());
        if let Some(batch) = outcome.batch {
            assert!(operations > 0, "{}: an empty batch", line);
            engine.apply(batch, outcome.effects).await.unwrap();
        }
        (outcome.reply, operations)
    }

    /// `XADD` on a per-element stream writes one entry and the header,
    /// whatever the size of the stream; a refused one writes nothing.
    #[tokio::test]
    async fn xadd_writes_one_entry_and_the_header() {
        let dir = TempDir::new().unwrap();
        let options = StorageOptions {
            new_database_format: 2,
            sync_mode: SyncMode::No,
            inline_max_entries: 2,
            ..StorageOptions::default()
        };
        let storage = RocksDBStorage::with_options(dir.path().join("db"), &options).unwrap();
        let id = |text: &str| Response::String(Some(text.to_string()));
        assert_eq!(run(&storage, "XADD x * f v").await, (id("100-0"), 1));
        assert_eq!(run(&storage, "XADD x * f v").await, (id("100-1"), 1));
        // Conversion: the directory record, the header and three entries.
        assert_eq!(run(&storage, "XADD x * f v").await, (id("100-2"), 5));
        for round in 3..40 {
            assert_eq!(run(&storage, "XADD x * f v").await, (id(&format!("100-{}", round)), 2));
        }
        assert_eq!(run(&storage, "XADD x 200-5 f v g w").await, (id("200-5"), 2));
        for refused in ["XADD x 200-5 f v", "XADD x 100-* f v", "XADD x 1 f v"] {
            let (reply, operations) = run(&storage, refused).await;
            assert!(matches!(reply, Response::Error(_)), "{}: {:?}", refused, reply);
            assert_eq!(operations, 0, "{}", refused);
        }
        for line in ["XLEN x", "XRANGE x - +", "XRANGE x 100-5 150 COUNT 3"] {
            assert_eq!(run(&storage, line).await.1, 0, "{}", line);
        }
        assert_eq!(run(&storage, "XLEN x").await.0, Response::Integer(41));
        assert!(storage.check().unwrap().unwrap().is_clean());
    }
}

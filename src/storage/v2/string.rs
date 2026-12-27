//! String commands: `GET`, `SET`, `INCR`, `DECR`, `INCRBY`, `DECRBY`, `APPEND`.
//!
//! A string is the header's fixed part followed by the value's bytes.

use super::header::{begin_record, Encoding, ValueType};
use super::changes::Changes;
use super::keys;
use super::{bulk, text, write_outcome, Change, Outcome, State, V2Engine};
use crate::error::{DiskDBError, Result};
use crate::protocol::Response;

pub(super) const NOT_AN_INTEGER: &str = "Value is not an integer";
pub(super) const OVERFLOW: &str = "Increment or decrement would overflow";

/// A string record with the given expiry.
fn string_record(value: &[u8], expiry_ms: Option<u64>) -> Vec<u8> {
    let mut record = begin_record(ValueType::String, Encoding::Raw, false, expiry_ms, value.len());
    record.extend_from_slice(value);
    record
}

impl V2Engine {
    pub(super) fn get(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        Ok(Outcome::reply(match state.typed(key, ValueType::String)? {
            Some(existing) => bulk(key, existing.body)?,
            None => Response::Null,
        }))
    }

    /// `SET` replaces a value of any type and clears its expiry. The old
    /// value is read only to learn whether replacing it takes more than
    /// overwriting its header: a per-element collection is torn down in the
    /// same batch.
    ///
    /// With [`EngineTuning::blind_set`](super::EngineTuning::blind_set) the
    /// read is skipped when it cannot matter. A per-element collection has
    /// a directory record `00 02 key` from the batch that creates it to the
    /// batch that removes it, so a key without one holds nothing that
    /// outlives its header, and putting the new header over the old one is
    /// the whole change. `key_may_exist` answers "certainly no directory
    /// record" from the memtables and the table filters without reading a
    /// data block, and is never wrong in that direction; any other answer
    /// takes the reading path. The command holds the key's lock, so no
    /// other command can give the key a directory record in between.
    ///
    /// What the blind path does not do: decode the header it replaces. A
    /// damaged record at the key is overwritten instead of reported.
    pub(super) fn set(&self, key: &str, value: &str, now: u64) -> Result<Outcome> {
        if self.tuning.blind_set {
            keys::check_user_key(key)?;
            if !self.db.key_may_exist(keys::directory_key(key.as_bytes())) {
                self.counters.blind_sets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut changes = Changes::new();
                changes.put_header(key, &string_record(value.as_bytes(), None));
                return Ok(changes.into_outcome(Response::Ok));
            }
        }
        let record = self.read(key)?;
        let replaced = State::of(key, record.as_deref(), now)?.replaced(key)?;
        let mut changes = Changes::replacing(key, replaced);
        changes.put_header(key, &string_record(value.as_bytes(), None));
        Ok(changes.into_outcome(Response::Ok))
    }

    pub(super) fn incr_by(&self, key: &str, delta: i64, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (existing, stale) = state.typed_for_write(key, ValueType::String)?;
        let (value, expiry_ms) = match existing {
            Some(existing) => {
                // The Redis rule: `+12`, `012` and `-0` are text, not integers.
                let current: i64 = crate::protocol::parse_integer(&text(key, existing.body)?)
                    .ok_or_else(|| DiskDBError::Command(NOT_AN_INTEGER.to_string()))?;
                let value = current.checked_add(delta).ok_or_else(|| DiskDBError::Command(OVERFLOW.to_string()))?;
                (value, existing.expiry_ms)
            }
            None => (delta, None),
        };
        let record = string_record(value.to_string().as_bytes(), expiry_ms);
        Ok(write_outcome(key, stale, Response::Integer(value), Change::Put(record)))
    }

    pub(super) fn append(&self, key: &str, value: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (existing, stale) = state.typed_for_write(key, ValueType::String)?;
        let (old, expiry_ms) = match existing {
            Some(existing) => (existing.body, existing.expiry_ms),
            None => (&[][..], None),
        };
        let mut record = begin_record(ValueType::String, Encoding::Raw, false, expiry_ms, old.len() + value.len());
        record.extend_from_slice(old);
        record.extend_from_slice(value.as_bytes());
        let len = old.len() + value.len();
        Ok(write_outcome(key, stale, Response::Integer(len as i64), Change::Put(record)))
    }
}

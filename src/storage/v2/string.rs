//! String commands: `GET`, `SET`, `SETNX`, `STRLEN`, `MGET`, `MSET`, `INCR`,
//! `DECR`, `INCRBY`, `DECRBY`, `APPEND`, `GETRANGE`.
//!
//! A string is the header's fixed part followed by the value's bytes.

use super::header::{begin_record, Encoding, ValueType};
use super::changes::Changes;
use super::keys;
use super::{bulk, text, write_outcome, Change, Outcome, State, V2Engine};
use crate::error::{DiskDBError, Result};
use crate::protocol::{invalid_expire_time, Response, SetCondition, SetExpiry};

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
            if self.certainly_no_directory_record(key) {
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

    /// `SET` with options, `SETNX`, `SETEX` and `PSETEX`.
    ///
    /// `on_set` and `on_kept` are the replies when the value was and was
    /// not set; with `get` the reply is instead the string the key held
    /// before, or nil, and a key that holds another type is the
    /// `WRONGTYPE` error and is left as it is.
    ///
    /// `expiry` says what becomes of the key's expiry time: cleared, kept
    /// (`KEEPTTL`; the time of a live value of any type), or set. A time
    /// that cannot be counted is the error Redis gives, naming `command`,
    /// before the key is looked at. A time that has passed (possible with
    /// `EXAT` and `PXAT` only) leaves the key deleted: the value would
    /// have expired the moment it was set.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn set_with(
        &self,
        key: &str,
        value: &str,
        condition: Option<SetCondition>,
        get: bool,
        expiry: SetExpiry,
        command: &str,
        (on_set, on_kept): (Response, Response),
        now: u64,
    ) -> Result<Outcome> {
        let at = match expiry {
            SetExpiry::At(time) => Some(time.resolve_positive(now).ok_or_else(|| invalid_expire_time(command))?),
            SetExpiry::Clear | SetExpiry::Keep => None,
        };
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let old = match get {
            true => Some(match state.typed(key, ValueType::String)? {
                Some(existing) => bulk(key, existing.body)?,
                None => Response::Null,
            }),
            false => None,
        };
        let exists = state.live_type().is_some();
        let wanted = match condition {
            None => true,
            Some(SetCondition::IfAbsent) => !exists,
            Some(SetCondition::IfExists) => exists,
        };
        if !wanted {
            // Nothing is set; an expired record goes.
            return Ok(write_outcome(key, state.stale(key)?, old.unwrap_or(on_kept), Change::None));
        }
        let replaced = state.replaced(key)?;
        let mut changes = Changes::replacing(key, replaced);
        let expiry_ms = match (expiry, state) {
            (SetExpiry::Keep, State::Live(header)) => header.expiry_ms,
            _ => at.map(|at| at as u64),
        };
        if at.is_some_and(|at| at <= i64::try_from(now).unwrap_or(i64::MAX)) {
            if replaced != super::changes::Leftover::None {
                changes.delete_header(key);
            }
        } else {
            changes.put_header(key, &string_record(value.as_bytes(), expiry_ms));
        }
        Ok(changes.into_outcome(old.unwrap_or(on_set)))
    }

    /// `STRLEN`: the length in bytes; 0 for a missing key.
    pub(super) fn strlen(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let len = state.typed(key, ValueType::String)?.map_or(0, |existing| existing.body.len());
        Ok(Outcome::reply(Response::Integer(len as i64)))
    }

    /// `GETRANGE`: the bytes `start..=end` of the string; empty for a
    /// missing key. Bytes that are not text by themselves are refused.
    pub(super) fn getrange(&self, key: &str, start: i64, end: i64, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let part = match state.typed(key, ValueType::String)? {
            Some(existing) => crate::protocol::byte_range(existing.body, start, end),
            None => &[],
        };
        Ok(Outcome::reply(match std::str::from_utf8(part) {
            Ok(part) => Response::String(Some(part.to_string())),
            Err(_) => Response::Error(crate::protocol::RANGE_SPLITS_A_CHARACTER.to_string()),
        }))
    }

    /// `MGET`: the string at each key; nil for a key that is missing or
    /// holds another type. A request that names a reserved key is refused.
    pub(super) fn mget(&self, keys: &[String], now: u64) -> Result<Outcome> {
        for key in keys {
            keys::check_user_key(key)?;
        }
        let mut reply = Vec::with_capacity(keys.len());
        for key in keys {
            let record = self.read(key)?;
            reply.push(match State::of(key, record.as_deref(), now)? {
                State::Live(header) if header.value_type == ValueType::String => bulk(key, header.body)?,
                _ => Response::Null,
            });
        }
        Ok(Outcome::reply(Response::Array(reply)))
    }

    /// The batch of `MSET`: every key is set as `SET` sets it, in the one
    /// batch, so that all of them are set or none is. A key named more
    /// than once gets the last value given for it. A request that names a
    /// reserved key does nothing.
    pub(super) fn mset(&self, pairs: &[(String, String)], now: u64) -> Result<Outcome> {
        for (key, _) in pairs {
            keys::check_user_key(key)?;
        }
        let mut last: std::collections::HashMap<&str, usize> = std::collections::HashMap::with_capacity(pairs.len());
        for (index, (key, _)) in pairs.iter().enumerate() {
            last.insert(key, index);
        }
        let mut changes = Changes::new();
        for (index, (key, value)) in pairs.iter().enumerate() {
            if last[key.as_str()] != index {
                continue;
            }
            let record = self.read(key)?;
            // What `SET` removes: a per-element collection is torn down.
            if let super::changes::Leftover::PerElement(cid) = State::of(key, record.as_deref(), now)?.replaced(key)? {
                changes.teardown(key, cid);
            }
            changes.put_header(key, &string_record(value.as_bytes(), None));
        }
        Ok(changes.into_outcome(Response::Ok))
    }

    /// `Storage::set_strings`: as `MSET`.
    pub(crate) async fn set_strings(&self, pairs: &[(String, String)], now: u64) -> Result<()> {
        let outcome = self.mset(pairs, now)?;
        if let Some(batch) = outcome.batch {
            self.apply(batch, outcome.effects).await?;
        }
        Ok(())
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

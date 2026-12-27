//! Key expiry: `EXPIRE`, `PEXPIRE`, `EXPIREAT`, `PEXPIREAT`, `TTL`, `PTTL`,
//! `EXPIRETIME`, `PEXPIRETIME`, `PERSIST`, `GETEX` and `GETDEL`, and what
//! the background sweeper needs: a walk over the headers that finds the
//! expired ones, and the removal of one of them.
//!
//! The expiry time of a key is in its header and nowhere else. Giving a key
//! a time, changing it or taking it away rewrites the header with or
//! without the 8 bytes; the body is copied as it is, so for a per-element
//! collection of any size the change is one small record.
//!
//! A key is expired once its time is reached: `expiry_ms <= now`. Every
//! command then sees it as absent (see [`State`]); the record itself stays
//! until a write command comes across it or the sweeper does. The sweeper
//! removes a key through [`V2Engine::remove_if_expired`], which reads the
//! header again under the key's lock and removes it as `DEL` would,
//! teardown of a per-element collection included.

use super::changes::{Changes, Leftover};
use super::header::{begin_record, Header, ValueType};
use super::{bulk, keys, leftover_of, write_outcome, Change, Outcome, State, V2Engine};
use crate::error::Result;
use crate::protocol::{invalid_expire_time, ExpireFlags, ExpireTime, GetExpiry, Response, TtlKind, TTL_NO_KEY};
use crate::storage::engine::ExpiredScan;
use crate::storage::format;
use rocksdb::{ReadOptions, DB};

/// The record of `header` with another expiry time (or none) and the same
/// body.
pub(super) fn with_expiry(header: &Header<'_>, expiry_ms: Option<u64>) -> Vec<u8> {
    let mut record =
        begin_record(header.value_type, header.encoding, header.freeform, expiry_ms, header.body.len());
    record.extend_from_slice(header.body);
    record
}

/// `now_ms` as the signed number an expiry time is compared with.
fn signed(now_ms: u64) -> i64 {
    i64::try_from(now_ms).unwrap_or(i64::MAX)
}

impl V2Engine {
    /// `EXPIRE` and its three siblings. The time is checked before the key
    /// is looked at, as in Redis, so a time that cannot be counted is an
    /// error for a key that does not exist as well.
    pub(super) fn expire(&self, key: &str, time: ExpireTime, flags: ExpireFlags, now: u64) -> Result<Outcome> {
        let when = time.resolve(now).ok_or_else(|| invalid_expire_time(time.expire_command()))?;
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let State::Live(header) = state else {
            // No key. An expired record goes.
            return Ok(write_outcome(key, state.stale(key)?, Response::Integer(0), Change::None));
        };
        if !flags.allow(header.expiry_ms, when) {
            return Ok(Outcome::reply(Response::Integer(0)));
        }
        if when <= signed(now) {
            // A time that has passed: the key is deleted at once.
            let mut changes = Changes::replacing(key, leftover_of(key, &header)?);
            changes.delete_header(key);
            return Ok(changes.into_outcome(Response::Integer(1)));
        }
        let when = when as u64;
        if header.expiry_ms == Some(when) {
            return Ok(Outcome::reply(Response::Integer(1)));
        }
        Ok(write_outcome(key, Leftover::None, Response::Integer(1), Change::Put(with_expiry(&header, Some(when)))))
    }

    /// `TTL`, `PTTL`, `EXPIRETIME` and `PEXPIRETIME`.
    pub(super) fn ttl(&self, key: &str, kind: TtlKind, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let reply = match State::of(key, record.as_deref(), now)? {
            State::Live(header) => kind.reply(header.expiry_ms, now),
            State::Absent | State::Expired(_) => TTL_NO_KEY,
        };
        Ok(Outcome::reply(Response::Integer(reply)))
    }

    /// `PERSIST`: 1 if the key had an expiry time, which it loses.
    pub(super) fn persist(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        match state {
            State::Live(header) if header.expiry_ms.is_some() => {
                Ok(write_outcome(key, Leftover::None, Response::Integer(1), Change::Put(with_expiry(&header, None))))
            }
            State::Live(_) => Ok(Outcome::reply(Response::Integer(0))),
            State::Absent | State::Expired(_) => {
                Ok(write_outcome(key, state.stale(key)?, Response::Integer(0), Change::None))
            }
        }
    }

    /// `GETEX`: the string at the key, whose expiry time is set or removed
    /// as the option says. A time that has passed deletes the key. As in
    /// Redis the option is checked before the key is looked at.
    pub(super) fn getex(&self, key: &str, expiry: Option<GetExpiry>, now: u64) -> Result<Outcome> {
        let wanted = match expiry {
            None => None,
            Some(GetExpiry::Persist) => Some(None),
            Some(GetExpiry::At(time)) => {
                Some(Some(time.resolve_positive(now).ok_or_else(|| invalid_expire_time("getex"))?))
            }
        };
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (existing, stale) = state.typed_for_write(key, ValueType::String)?;
        let Some(existing) = existing else {
            return Ok(write_outcome(key, stale, Response::Null, Change::None));
        };
        let reply = bulk(key, existing.body)?;
        let change = match wanted {
            None => Change::None,
            Some(None) if existing.expiry_ms.is_none() => Change::None,
            Some(Some(when)) if when <= signed(now) => Change::Delete,
            Some(Some(when)) if existing.expiry_ms == Some(when as u64) => Change::None,
            Some(wanted) => {
                let expiry_ms = wanted.map(|when| when as u64);
                let mut record = begin_record(ValueType::String, super::header::Encoding::Raw, false, expiry_ms, existing.body.len());
                record.extend_from_slice(existing.body);
                Change::Put(record)
            }
        };
        Ok(write_outcome(key, Leftover::None, reply, change))
    }

    /// `GETDEL`: the string at the key, which is deleted.
    pub(super) fn getdel(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (existing, stale) = state.typed_for_write(key, ValueType::String)?;
        match existing {
            Some(existing) => Ok(write_outcome(key, Leftover::None, bulk(key, existing.body)?, Change::Delete)),
            None => Ok(write_outcome(key, stale, Response::Null, Change::None)),
        }
    }

    /// The batch that removes the value at `key` if it has expired at
    /// `now`, as `DEL` would remove it; `None` if the key holds nothing or
    /// a live value.
    pub(super) fn expired_removal(&self, key: &str, now: u64) -> Result<Option<Changes>> {
        let record = self.read(key)?;
        match State::of(key, record.as_deref(), now)? {
            State::Expired(header) => {
                let mut changes = Changes::replacing(key, leftover_of(key, &header)?);
                changes.delete_header(key);
                Ok(Some(changes))
            }
            State::Absent | State::Live(_) => Ok(None),
        }
    }

    /// Remove the value at `key` if it has expired at `now`. True if it
    /// was removed. The caller holds the key's lock, so the header that is
    /// read here is the one that is removed.
    pub(crate) async fn remove_if_expired(&self, key: &str, now: u64) -> Result<bool> {
        let Some(changes) = self.expired_removal(key, now)? else {
            return Ok(false);
        };
        let (batch, effects) = changes.into_parts();
        self.apply(batch, effects).await?;
        Ok(true)
    }
}

/// Walk the headers of `db` in key order, starting after the key `after`
/// (from the first key for `None`), and return the keys among the next
/// `budget` headers that have expired at `now`.
///
/// Only headers are read: the walk steps over the reserved namespace, where
/// the element records are, with one seek. A header that does not decode is
/// stepped over; the consistency checker reports it. So is an expired key
/// that is not valid UTF-8, which no command can name.
///
/// Nothing is locked and nothing is removed: a key in the result may have
/// been written again by the time the caller looks at it, which is why the
/// caller removes it with [`V2Engine::remove_if_expired`].
pub(crate) fn expired_keys(db: &DB, after: Option<&[u8]>, budget: usize, now: u64) -> Result<ExpiredScan> {
    // Keys of every prefix are wanted: the database may be open with a
    // prefix extractor.
    let mut options = ReadOptions::default();
    options.set_total_order_seek(true);
    // The walk must not push what the commands use out of the block cache.
    options.fill_cache(false);
    let mut iterator = db.raw_iterator_opt(options);
    match after {
        None => iterator.seek_to_first(),
        Some(after) => {
            iterator.seek(after);
            if iterator.key() == Some(after) {
                iterator.next();
            }
        }
    }
    let mut scan = ExpiredScan::default();
    let mut last: Option<Vec<u8>> = None;
    while let Some(key) = iterator.key() {
        if format::is_reserved_key(key) {
            // Step over the whole reserved namespace at once.
            iterator.seek([format::RESERVED_KEY_PREFIX + 1]);
            continue;
        }
        if scan.scanned >= budget as u64 {
            // More keys follow: the next walk begins after the last one
            // this walk looked at.
            scan.next = last;
            return Ok(scan);
        }
        scan.scanned += 1;
        if let Some(Ok(header)) = iterator.value().map(Header::decode) {
            if header.expiry_ms.is_some() {
                scan.with_expiry += 1;
            }
            if header.is_expired(now) {
                if let Ok(key) = std::str::from_utf8(key) {
                    if keys::check_user_key(key).is_ok() {
                        scan.expired.push(key.to_string());
                    }
                }
            }
        }
        last = Some(key.to_vec());
        iterator.next();
    }
    iterator.status()?;
    // The end of the keys: the next walk begins at the first one.
    scan.next = None;
    Ok(scan)
}

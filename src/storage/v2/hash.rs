//! Hash commands: `HSET`, `HGET`, `HMGET`, `HLEN`, `HDEL`, `HGETALL`,
//! `HEXISTS`, `HINCRBY`, `HKEYS`, `HVALS`.
//!
//! Fields are stored in ascending byte order, which is also the order
//! `HGETALL` returns them in.
//!
//! | Encoding | Layout |
//! |---|---|
//! | inline | the header's body holds every field and value |
//! | per-element | the header's body is `cid, count`; each field is the record `00 01 cid 00 field` whose value is the field's value |

use super::changes::Changes;
use super::check::ElementChecker;
use super::header::{begin_record, per_element_record, CountedBody, Encoding, Header, PerElementBody, ValueType};
use super::keys::PART_MAIN;
use super::set::sorted_distinct;
use super::{bulk, inline, keys, text, write_outcome, Change, Outcome, State, Stored, V2Engine};
use crate::data_types::DataType;
use crate::error::Result;
use crate::protocol::{parse_integer, Response, HASH_VALUE_NOT_AN_INTEGER, INCREMENT_OVERFLOW};
use std::collections::HashMap;

fn hash_record(expiry_ms: Option<u64>, pairs: &[(&[u8], &[u8])]) -> Vec<u8> {
    let size: usize = pairs.iter().map(|(field, value)| field.len() + value.len() + 6).sum();
    let mut record = begin_record(ValueType::Hash, Encoding::Inline, false, expiry_ms, size + 10);
    inline::encode_hash(&mut record, pairs.iter().copied());
    record
}

fn hash_header(expiry_ms: Option<u64>, cid: u64, count: u64) -> Vec<u8> {
    per_element_record(ValueType::Hash, expiry_ms, &PerElementBody::Counted(CountedBody { cid, count }))
}

impl V2Engine {
    /// Add to `changes` the records that make `pairs` (ascending by field,
    /// each field once) the hash at `key`: one inline header, or, above the
    /// thresholds, a per-element header, its directory record and one record
    /// per field. `changes` must already hold the removal of whatever the
    /// hash replaces.
    fn store_hash(
        &self,
        changes: &mut Changes,
        key: &str,
        expiry_ms: Option<u64>,
        pairs: &[(&[u8], &[u8])],
    ) -> Result<()> {
        let record = hash_record(expiry_ms, pairs);
        if self.fits_inline(pairs.len(), record.len()) {
            changes.put_header(key, &record);
            return Ok(());
        }
        let cid = self.new_collection(changes, key)?;
        changes.put_header(key, &hash_header(expiry_ms, cid, pairs.len() as u64));
        for (field, value) in pairs {
            changes.put_element(cid, PART_MAIN, field, value);
        }
        Ok(())
    }

    /// The value of `field` in the hash at `key`, decoded for a read.
    fn hash_lookup(&self, key: &str, field: &str, now: u64) -> Result<Option<String>> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        match state.stored::<CountedBody>(key, ValueType::Hash)? {
            None => Ok(None),
            Some(Stored::Inline(existing)) => {
                let pairs = inline::decode_hash(existing.body).map_err(|e| keys::corrupt(key, e))?;
                match pairs.binary_search_by(|(stored, _)| (*stored).cmp(field.as_bytes())) {
                    Ok(at) => Ok(Some(text(key, pairs[at].1)?)),
                    Err(_) => Ok(None),
                }
            }
            Some(Stored::PerElement { body, .. }) => match self.element(body.cid, PART_MAIN, field.as_bytes())? {
                Some(value) => Ok(Some(text(key, &value)?)),
                None => Ok(None),
            },
        }
    }

    /// `HSET` with one field or with many: every field is set in the one
    /// batch, and the reply is the number of fields that were new. A field
    /// given more than once gets the last value given for it and counts
    /// once.
    pub(super) fn hset(&self, key: &str, given: &[(String, String)], now: u64) -> Result<Outcome> {
        // Ascending by field, each field once with its last value. The sort
        // is stable, so the last of equal fields is the last one given.
        let mut new: Vec<(&[u8], &[u8])> =
            given.iter().map(|(field, value)| (field.as_bytes(), value.as_bytes())).collect();
        if new.len() > 1 {
            new.sort_by(|a, b| a.0.cmp(b.0));
            let mut distinct: Vec<(&[u8], &[u8])> = Vec::with_capacity(new.len());
            for pair in new {
                match distinct.last_mut() {
                    Some(last) if last.0 == pair.0 => *last = pair,
                    _ => distinct.push(pair),
                }
            }
            new = distinct;
        }

        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (stored, stale) = state.stored_for_write::<CountedBody>(key, ValueType::Hash)?;
        let (old, expiry_ms) = match stored {
            Some(Stored::PerElement { body, expiry_ms }) => {
                // One point read per field to learn whether it is new; the
                // field's record is written either way, the header only
                // when the count changes.
                let mut changes = Changes::new();
                let mut added = 0u64;
                for (field, value) in &new {
                    if self.element(body.cid, PART_MAIN, field)?.is_none() {
                        added += 1;
                    }
                    changes.put_element(body.cid, PART_MAIN, field, value);
                }
                if added > 0 {
                    changes.put_header(key, &hash_header(expiry_ms, body.cid, body.count.saturating_add(added)));
                }
                return Ok(changes.into_outcome(Response::Integer(added as i64)));
            }
            Some(Stored::Inline(existing)) => {
                (inline::decode_hash(existing.body).map_err(|e| keys::corrupt(key, e))?, existing.expiry_ms)
            }
            None => (Vec::new(), None),
        };
        // Merge the two ascending lists; a new value replaces an old one.
        let mut pairs: Vec<(&[u8], &[u8])> = Vec::with_capacity(old.len() + new.len());
        let mut added = 0i64;
        let mut old = old.into_iter().peekable();
        for pair in new {
            while let Some(kept) = old.next_if(|stored| stored.0 < pair.0) {
                pairs.push(kept);
            }
            if old.next_if(|stored| stored.0 == pair.0).is_none() {
                added += 1;
            }
            pairs.push(pair);
        }
        pairs.extend(old);
        let mut changes = Changes::replacing(key, stale);
        self.store_hash(&mut changes, key, expiry_ms, &pairs)?;
        Ok(changes.into_outcome(Response::Integer(added)))
    }

    /// `HMGET`: the value of each field, nil for one the hash does not
    /// have; all nil for a missing key.
    pub(super) fn hmget(&self, key: &str, fields: &[String], now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let mut reply = Vec::with_capacity(fields.len());
        match state.stored::<CountedBody>(key, ValueType::Hash)? {
            None => reply.resize(fields.len(), Response::Null),
            Some(Stored::Inline(existing)) => {
                let pairs = inline::decode_hash(existing.body).map_err(|e| keys::corrupt(key, e))?;
                for field in fields {
                    reply.push(match pairs.binary_search_by(|(stored, _)| (*stored).cmp(field.as_bytes())) {
                        Ok(at) => bulk(key, pairs[at].1)?,
                        Err(_) => Response::Null,
                    });
                }
            }
            Some(Stored::PerElement { body, .. }) => {
                for field in fields {
                    reply.push(match self.element(body.cid, PART_MAIN, field.as_bytes())? {
                        Some(value) => bulk(key, &value)?,
                        None => Response::Null,
                    });
                }
            }
        }
        Ok(Outcome::reply(Response::Array(reply)))
    }

    /// `HLEN`: the number of fields; 0 for a missing key. A per-element
    /// hash keeps its count in the header, so nothing is scanned.
    pub(super) fn hlen(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let count = match state.stored::<CountedBody>(key, ValueType::Hash)? {
            None => 0,
            Some(Stored::Inline(existing)) => {
                inline::decode_hash(existing.body).map_err(|e| keys::corrupt(key, e))?.len() as u64
            }
            Some(Stored::PerElement { body, .. }) => body.count,
        };
        Ok(Outcome::reply(Response::Integer(count as i64)))
    }

    pub(super) fn hget(&self, key: &str, field: &str, now: u64) -> Result<Outcome> {
        Ok(Outcome::reply(match self.hash_lookup(key, field, now)? {
            Some(value) => Response::String(Some(value)),
            None => Response::Null,
        }))
    }

    pub(super) fn hexists(&self, key: &str, field: &str, now: u64) -> Result<Outcome> {
        let found = self.hash_lookup(key, field, now)?.is_some();
        Ok(Outcome::reply(Response::Integer(i64::from(found))))
    }

    /// `HINCRBY`: add `delta` to the integer in `field`, which counts as 0
    /// if the hash or the field does not exist, and store the sum as
    /// `HSET` stores a value. The reply is the sum. A value that is not an
    /// integer as `INCR` reads one, and a sum outside 64 bits, are errors
    /// and change nothing.
    pub(super) fn hincrby(&self, key: &str, field: &str, delta: i64, now: u64) -> Result<Outcome> {
        let current = match self.hash_lookup(key, field, now)? {
            Some(value) => match parse_integer(&value) {
                Some(current) => current,
                None => return Ok(Outcome::reply(Response::Error(HASH_VALUE_NOT_AN_INTEGER.to_string()))),
            },
            None => 0,
        };
        let Some(value) = current.checked_add(delta) else {
            return Ok(Outcome::reply(Response::Error(INCREMENT_OVERFLOW.to_string())));
        };
        let mut outcome = self.hset(key, &[(field.to_string(), value.to_string())], now)?;
        outcome.reply = Response::Integer(value);
        Ok(outcome)
    }

    /// `HKEYS` (`values` false) and `HVALS` (`values` true): every field,
    /// or every value, in ascending field order.
    pub(super) fn hash_half(&self, key: &str, values: bool, now: u64) -> Result<Outcome> {
        let mut outcome = self.hgetall(key, now)?;
        if let Response::Array(pairs) = outcome.reply {
            let wanted = usize::from(values);
            outcome.reply =
                Response::Array(pairs.into_iter().enumerate().filter(|(at, _)| at % 2 == wanted).map(|(_, item)| item).collect());
        }
        Ok(outcome)
    }

    /// A hash that becomes empty is deleted.
    pub(super) fn hdel(&self, key: &str, fields: &[String], now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (stored, stale) = state.stored_for_write::<CountedBody>(key, ValueType::Hash)?;
        let unwanted = sorted_distinct(fields);
        let existing = match stored {
            // Nothing to remove from; an expired record goes.
            None => return Ok(write_outcome(key, stale, Response::Integer(0), Change::None)),
            Some(Stored::PerElement { body, expiry_ms }) => {
                let mut changes = Changes::new();
                let mut removed = 0u64;
                for field in unwanted {
                    if self.element(body.cid, PART_MAIN, field)?.is_some() {
                        changes.delete_element(body.cid, PART_MAIN, field);
                        removed += 1;
                    }
                }
                if removed >= body.count {
                    // Every field was deleted one by one above.
                    changes.end_collection(key);
                } else if removed > 0 {
                    changes.put_header(key, &hash_header(expiry_ms, body.cid, body.count - removed));
                }
                return Ok(changes.into_outcome(Response::Integer(removed as i64)));
            }
            Some(Stored::Inline(existing)) => existing,
        };
        let old = inline::decode_hash(existing.body).map_err(|e| keys::corrupt(key, e))?;
        let kept: Vec<(&[u8], &[u8])> =
            old.iter().copied().filter(|(field, _)| unwanted.binary_search(field).is_err()).collect();
        let reply = Response::Integer((old.len() - kept.len()) as i64);
        let mut changes = Changes::new();
        if kept.is_empty() {
            changes.delete_header(key);
        } else if kept.len() != old.len() {
            self.store_hash(&mut changes, key, existing.expiry_ms, &kept)?;
        }
        Ok(changes.into_outcome(reply))
    }

    /// Every field and value of the per-element hash `cid`, in ascending
    /// field order.
    fn scan_fields(&self, key: &str, cid: u64, count: u64) -> Result<Vec<(String, String)>> {
        // The count is a hint for the allocation only, and a corrupt one
        // must not drive it.
        let mut pairs = Vec::with_capacity(count.min(1 << 16) as usize);
        let mut scan = self.scan(cid, PART_MAIN);
        scan.first();
        while let Some((field, value)) = scan.current()? {
            pairs.push((text(key, field)?, text(key, value)?));
            scan.next();
        }
        Ok(pairs)
    }

    pub(super) fn hgetall(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let reply = match state.stored::<CountedBody>(key, ValueType::Hash)? {
            None => Vec::new(),
            Some(Stored::Inline(existing)) => {
                let pairs = inline::decode_hash(existing.body).map_err(|e| keys::corrupt(key, e))?;
                let mut reply = Vec::with_capacity(pairs.len() * 2);
                for (field, value) in pairs {
                    reply.push(bulk(key, field)?);
                    reply.push(bulk(key, value)?);
                }
                reply
            }
            Some(Stored::PerElement { body, .. }) => {
                let pairs = self.scan_fields(key, body.cid, body.count)?;
                let mut reply = Vec::with_capacity(pairs.len() * 2);
                for (field, value) in pairs {
                    reply.push(Response::String(Some(field)));
                    reply.push(Response::String(Some(value)));
                }
                reply
            }
        };
        Ok(Outcome::reply(Response::Array(reply)))
    }

    /// `Storage::get` on a hash: the whole value under `header`.
    pub(super) fn whole_hash(&self, key: &str, header: &Header<'_>) -> Result<DataType> {
        let hash: HashMap<String, String> = match header.per_element().map_err(|e| keys::corrupt(key, e))? {
            None => {
                let pairs = inline::decode_hash(header.body).map_err(|e| keys::corrupt(key, e))?;
                let mut hash = HashMap::with_capacity(pairs.len());
                for (field, value) in pairs {
                    hash.insert(text(key, field)?, text(key, value)?);
                }
                hash
            }
            Some(PerElementBody::Counted(body)) => self.scan_fields(key, body.cid, body.count)?.into_iter().collect(),
            Some(_) => return Err(keys::corrupt_content(key, "the per-element body is not the one its type has")),
        };
        Ok(DataType::Hash(hash))
    }

    /// `Storage::set` with a hash: add to `changes` the records that make
    /// `hash` the value at `key`, inline or per-element by the thresholds.
    pub(super) fn store_whole_hash(
        &self,
        changes: &mut Changes,
        key: &str,
        hash: &HashMap<String, String>,
    ) -> Result<()> {
        let mut sorted: Vec<(&[u8], &[u8])> =
            hash.iter().map(|(field, value)| (field.as_bytes(), value.as_bytes())).collect();
        sorted.sort_unstable();
        self.store_hash(changes, key, None, &sorted)
    }
}

/// Checks the element records of a per-element hash: every record is a
/// field in part `00`, and there are as many as the header says.
pub(super) struct HashChecker {
    expected: u64,
    found: u64,
}

pub(super) fn element_checker(body: &PerElementBody) -> Option<Box<dyn ElementChecker>> {
    match body {
        PerElementBody::Counted(body) => Some(Box::new(HashChecker { expected: body.count, found: 0 })),
        _ => None,
    }
}

impl ElementChecker for HashChecker {
    fn element(&mut self, part: u8, suffix: &[u8], _value: &[u8], problems: &mut Vec<String>) {
        if part != PART_MAIN {
            problems.push(format!("a record in part {:#04x}, which a hash does not have (suffix {:02x?})", part, suffix));
            return;
        }
        self.found += 1;
    }

    fn finish(&mut self, problems: &mut Vec<String>) {
        if self.found != self.expected {
            problems.push(format!("the header counts {} fields but {} field records exist", self.expected, self.found));
        }
    }
}

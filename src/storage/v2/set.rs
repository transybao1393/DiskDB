//! Set commands: `SADD`, `SREM`, `SMEMBERS`, `SISMEMBER`, `SCARD`.
//!
//! Members are stored in ascending byte order, which is also the order
//! `SMEMBERS` returns them in.
//!
//! | Encoding | Layout |
//! |---|---|
//! | inline | the header's body holds every member |
//! | per-element | the header's body is `cid, count`; each member is the record `00 01 cid 00 member` with an empty value |

use super::changes::Changes;
use super::check::ElementChecker;
use super::header::{begin_record, per_element_record, CountedBody, Encoding, Header, PerElementBody, ValueType};
use super::keys::PART_MAIN;
use super::{bulk, inline, keys, text, write_outcome, Change, Outcome, State, Stored, V2Engine};
use crate::data_types::DataType;
use crate::error::Result;
use crate::protocol::Response;
use std::collections::HashSet;

fn set_record(expiry_ms: Option<u64>, members: &[&[u8]]) -> Vec<u8> {
    let mut record = begin_record(ValueType::Set, Encoding::Inline, false, expiry_ms, inline::list_len(members.iter().copied()));
    inline::encode_set(&mut record, members.iter().copied());
    record
}

fn set_header(expiry_ms: Option<u64>, cid: u64, count: u64) -> Vec<u8> {
    per_element_record(ValueType::Set, expiry_ms, &PerElementBody::Counted(CountedBody { cid, count }))
}

/// The distinct strings of `items` as bytes, in ascending order.
pub(super) fn sorted_distinct(items: &[String]) -> Vec<&[u8]> {
    let mut sorted: Vec<&[u8]> = items.iter().map(|item| item.as_bytes()).collect();
    sorted.sort_unstable();
    sorted.dedup();
    sorted
}

impl V2Engine {
    /// Add to `changes` the records that make `members` (ascending, each
    /// once) the set at `key`: one inline header, or, above the thresholds,
    /// a per-element header, its directory record and one record per member.
    /// `changes` must already hold the removal of whatever the set replaces.
    fn store_set(&self, changes: &mut Changes, key: &str, expiry_ms: Option<u64>, members: &[&[u8]]) -> Result<()> {
        let record = set_record(expiry_ms, members);
        if self.fits_inline(members.len(), record.len()) {
            changes.put_header(key, &record);
            return Ok(());
        }
        let cid = self.new_collection(changes, key)?;
        changes.put_header(key, &set_header(expiry_ms, cid, members.len() as u64));
        for member in members {
            changes.put_element(cid, PART_MAIN, member, &[]);
        }
        Ok(())
    }

    pub(super) fn sadd(&self, key: &str, members: &[String], now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (stored, stale) = state.stored_for_write::<CountedBody>(key, ValueType::Set)?;
        let new = sorted_distinct(members);
        let (old, expiry_ms) = match stored {
            Some(Stored::PerElement { body, expiry_ms }) => {
                // One point read per distinct member; only the new ones and
                // the header are written.
                let mut changes = Changes::new();
                let mut added = 0u64;
                for member in new {
                    if self.element(body.cid, PART_MAIN, member)?.is_none() {
                        changes.put_element(body.cid, PART_MAIN, member, &[]);
                        added += 1;
                    }
                }
                if added > 0 {
                    changes.put_header(key, &set_header(expiry_ms, body.cid, body.count.saturating_add(added)));
                }
                return Ok(changes.into_outcome(Response::Integer(added as i64)));
            }
            Some(Stored::Inline(existing)) => {
                (inline::decode_set(existing.body).map_err(|e| keys::corrupt(key, e))?, existing.expiry_ms)
            }
            None => (Vec::new(), None),
        };
        // Merge two ascending runs, counting what the set did not hold.
        let mut merged: Vec<&[u8]> = Vec::with_capacity(old.len() + new.len());
        let mut added = 0;
        let mut old_members = old.iter().copied().peekable();
        for member in new {
            while let Some(smaller) = old_members.next_if(|old| *old < member) {
                merged.push(smaller);
            }
            if old_members.next_if(|old| *old == member).is_none() {
                added += 1;
            }
            merged.push(member);
        }
        merged.extend(old_members);

        let reply = Response::Integer(added);
        // A key is created even when no member was given, as in format 1.
        if added == 0 && stored.is_some() {
            return Ok(Outcome::reply(reply));
        }
        let mut changes = Changes::replacing(key, stale);
        self.store_set(&mut changes, key, expiry_ms, &merged)?;
        Ok(changes.into_outcome(reply))
    }

    /// A set that becomes empty is deleted.
    pub(super) fn srem(&self, key: &str, members: &[String], now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (stored, stale) = state.stored_for_write::<CountedBody>(key, ValueType::Set)?;
        let unwanted = sorted_distinct(members);
        let existing = match stored {
            // Nothing to remove from; an expired record goes.
            None => return Ok(write_outcome(key, stale, Response::Integer(0), Change::None)),
            Some(Stored::PerElement { body, expiry_ms }) => {
                let mut changes = Changes::new();
                let mut removed = 0u64;
                for member in unwanted {
                    if self.element(body.cid, PART_MAIN, member)?.is_some() {
                        changes.delete_element(body.cid, PART_MAIN, member);
                        removed += 1;
                    }
                }
                if removed >= body.count {
                    // Every member was deleted one by one above.
                    changes.end_collection(key);
                } else if removed > 0 {
                    changes.put_header(key, &set_header(expiry_ms, body.cid, body.count - removed));
                }
                return Ok(changes.into_outcome(Response::Integer(removed as i64)));
            }
            Some(Stored::Inline(existing)) => existing,
        };
        let old = inline::decode_set(existing.body).map_err(|e| keys::corrupt(key, e))?;
        let kept: Vec<&[u8]> = old.iter().copied().filter(|member| unwanted.binary_search(member).is_err()).collect();
        let reply = Response::Integer((old.len() - kept.len()) as i64);
        let mut changes = Changes::new();
        if kept.is_empty() {
            changes.delete_header(key);
        } else if kept.len() != old.len() {
            self.store_set(&mut changes, key, existing.expiry_ms, &kept)?;
        }
        Ok(changes.into_outcome(reply))
    }

    /// Every member of the per-element set `cid`, in ascending order.
    fn scan_members(&self, key: &str, cid: u64, count: u64) -> Result<Vec<String>> {
        // The count is a hint for the allocation only, and a corrupt one
        // must not drive it.
        let mut members = Vec::with_capacity(count.min(1 << 16) as usize);
        let mut scan = self.scan(cid, PART_MAIN);
        scan.first();
        while let Some((member, _)) = scan.current()? {
            members.push(text(key, member)?);
            scan.next();
        }
        Ok(members)
    }

    pub(super) fn smembers(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let reply = match state.stored::<CountedBody>(key, ValueType::Set)? {
            None => Vec::new(),
            Some(Stored::Inline(existing)) => {
                let members = inline::decode_set(existing.body).map_err(|e| keys::corrupt(key, e))?;
                members.iter().map(|member| bulk(key, member)).collect::<Result<Vec<Response>>>()?
            }
            Some(Stored::PerElement { body, .. }) => self
                .scan_members(key, body.cid, body.count)?
                .into_iter()
                .map(|member| Response::String(Some(member)))
                .collect(),
        };
        Ok(Outcome::reply(Response::Array(reply)))
    }

    pub(super) fn sismember(&self, key: &str, member: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let found = match state.stored::<CountedBody>(key, ValueType::Set)? {
            None => false,
            Some(Stored::Inline(existing)) => {
                let members = inline::decode_set(existing.body).map_err(|e| keys::corrupt(key, e))?;
                members.binary_search(&member.as_bytes()).is_ok()
            }
            Some(Stored::PerElement { body, .. }) => self.element(body.cid, PART_MAIN, member.as_bytes())?.is_some(),
        };
        Ok(Outcome::reply(Response::Integer(i64::from(found))))
    }

    pub(super) fn scard(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let count = match state.stored::<CountedBody>(key, ValueType::Set)? {
            None => 0,
            Some(Stored::Inline(existing)) => {
                inline::decode_set(existing.body).map_err(|e| keys::corrupt(key, e))?.len() as u64
            }
            // The header's count is exact; nothing is scanned.
            Some(Stored::PerElement { body, .. }) => body.count,
        };
        Ok(Outcome::reply(Response::Integer(count as i64)))
    }

    /// `Storage::get` on a set: the whole value under `header`.
    pub(super) fn whole_set(&self, key: &str, header: &Header<'_>) -> Result<DataType> {
        let members: HashSet<String> = match header.per_element().map_err(|e| keys::corrupt(key, e))? {
            None => {
                let members = inline::decode_set(header.body).map_err(|e| keys::corrupt(key, e))?;
                members.into_iter().map(|member| text(key, member)).collect::<Result<HashSet<String>>>()?
            }
            Some(PerElementBody::Counted(body)) => self.scan_members(key, body.cid, body.count)?.into_iter().collect(),
            Some(_) => return Err(keys::corrupt_content(key, "the per-element body is not the one its type has")),
        };
        Ok(DataType::Set(members))
    }

    /// `Storage::set` with a set: add to `changes` the records that make
    /// `members` the value at `key`, inline or per-element by the
    /// thresholds.
    pub(super) fn store_whole_set(&self, changes: &mut Changes, key: &str, members: &HashSet<String>) -> Result<()> {
        let mut sorted: Vec<&[u8]> = members.iter().map(|member| member.as_bytes()).collect();
        sorted.sort_unstable();
        self.store_set(changes, key, None, &sorted)
    }
}

/// Checks the element records of a per-element set: every record is a
/// member in part `00` with an empty value, and there are as many as the
/// header says.
pub(super) struct SetChecker {
    expected: u64,
    found: u64,
}

pub(super) fn element_checker(body: &PerElementBody) -> Option<Box<dyn ElementChecker>> {
    match body {
        PerElementBody::Counted(body) => Some(Box::new(SetChecker { expected: body.count, found: 0 })),
        _ => None,
    }
}

impl ElementChecker for SetChecker {
    fn element(&mut self, part: u8, suffix: &[u8], value: &[u8], problems: &mut Vec<String>) {
        if part != PART_MAIN {
            problems.push(format!("a record in part {:#04x}, which a set does not have (suffix {:02x?})", part, suffix));
            return;
        }
        self.found += 1;
        if !value.is_empty() {
            problems.push(format!("member {:02x?} has a value of {} bytes; a set member's value is empty", suffix, value.len()));
        }
    }

    fn finish(&mut self, problems: &mut Vec<String>) {
        if self.found != self.expected {
            problems.push(format!("the header counts {} members but {} member records exist", self.expected, self.found));
        }
    }
}

//! Sorted-set commands: `ZADD`, `ZREM`, `ZRANGE`, `ZSCORE`, `ZCARD`,
//! `ZINCRBY`, `ZREVRANGE`, `ZRANGEBYSCORE`, `ZREVRANGEBYSCORE`, `ZCOUNT`,
//! `ZRANK`.
//!
//! Members are ordered by `(score, member)`, with the score in its sortable
//! 8-byte form. That is the order of `ZRANGE`.
//!
//! | Encoding | Layout |
//! |---|---|
//! | inline | the header's body holds every `(score, member)` pair in order, so a range is a slice |
//! | per-element | the header's body is `cid, count`; each member has two records: the primary `00 01 cid 00 member` whose value is the 8-byte score, and the index `00 01 cid 01 score member` with an empty value |
//!
//! The two records of a member are always written and deleted in the same
//! batch. `ZSCORE` is one read of the primary; `ZRANGE` walks the index,
//! from whichever end is nearer to the window it was asked for; `ZCARD` is
//! the header's count. A range by score seeks the index to the end of the
//! range it starts from and reads on until the other end or its `LIMIT`;
//! `ZCOUNT` walks the same records and `ZRANK` the index records before the
//! member's, so both cost as much as what they count.

use super::changes::Changes;
use super::check::ElementChecker;
use super::codec::{decode_score, encode_score};
use super::elements::PartScan;
use super::header::{begin_record, per_element_record, CountedBody, Encoding, Header, PerElementBody, ValueType};
use super::keys::{PART_MAIN, PART_SCORE_INDEX};
use super::set::sorted_distinct;
use super::{bulk, inline, keys, resolve_range, text, write_outcome, Change, Existing, Outcome, State, Stored, V2Engine};
use crate::data_types::{DataType, NOT_A_FLOAT};
use crate::error::{DiskDBError, Result};
use crate::protocol::{RangeLimit, Response, ScoreRange, SCORE_IS_NAN};
use std::collections::{BTreeMap, HashMap};

const SCORE_LEN: usize = 8;
const NOT_A_NUMBER: &str = "a sorted-set score is not a number";

fn zset_record(expiry_ms: Option<u64>, entries: &[(u64, &[u8])]) -> Vec<u8> {
    let size: usize = entries.iter().map(|(_, member)| member.len() + 11).sum();
    let mut record = begin_record(ValueType::ZSet, Encoding::Inline, false, expiry_ms, size + 10);
    inline::encode_zset(&mut record, entries.iter().copied());
    record
}

fn zset_header(expiry_ms: Option<u64>, cid: u64, count: u64) -> Vec<u8> {
    per_element_record(ValueType::ZSet, expiry_ms, &PerElementBody::Counted(CountedBody { cid, count }))
}

/// The suffix of a member's index record: its score, then the member.
fn index_suffix(score8: u64, member: &[u8]) -> Vec<u8> {
    let mut suffix = Vec::with_capacity(SCORE_LEN + member.len());
    suffix.extend_from_slice(&score8.to_be_bytes());
    suffix.extend_from_slice(member);
    suffix
}

/// The score in the value of a primary record, or the reason it is not one.
pub(super) fn primary_score(value: &[u8]) -> std::result::Result<u64, &'static str> {
    let bytes: [u8; SCORE_LEN] = value.try_into().map_err(|_| "a sorted-set member's value is not an 8-byte score")?;
    let score8 = u64::from_be_bytes(bytes);
    match decode_score(score8) {
        Some(_) => Ok(score8),
        None => Err(NOT_A_NUMBER),
    }
}

/// The score and the member in the suffix of an index record, or the reason
/// it is not one.
fn index_entry(suffix: &[u8]) -> std::result::Result<(u64, &[u8]), &'static str> {
    let Some((score, member)) = suffix.split_first_chunk::<SCORE_LEN>() else {
        return Err("a sorted-set index key is shorter than a score");
    };
    let score8 = u64::from_be_bytes(*score);
    match decode_score(score8) {
        Some(_) => Ok((score8, member)),
        None => Err(NOT_A_NUMBER),
    }
}

/// The text a score is replied with.
pub(super) fn score_text(key: &str, score8: u64) -> Result<Response> {
    let score = decode_score(score8).ok_or_else(|| keys::corrupt_content(key, NOT_A_NUMBER))?;
    Ok(Response::String(Some(score.to_string())))
}

/// The reply of `ZRANGE` for `window`, entries in order.
fn range_reply<'a>(
    key: &str,
    window: impl ExactSizeIterator<Item = (u64, &'a [u8])>,
    with_scores: bool,
) -> Result<Response> {
    let mut reply = Vec::with_capacity(window.len() * if with_scores { 2 } else { 1 });
    for (score8, member) in window {
        reply.push(bulk(key, member)?);
        if with_scores {
            reply.push(score_text(key, score8)?);
        }
    }
    Ok(Response::Array(reply))
}

fn inline_range(key: &str, existing: &Existing<'_>, start: i64, stop: i64, with_scores: bool) -> Result<Response> {
    let entries = inline::decode_zset(existing.body).map_err(|e| keys::corrupt(key, e))?;
    let window = &entries[resolve_range(start, stop, entries.len())];
    range_reply(key, window.iter().copied(), with_scores)
}

/// The entries at positions `start..=stop` (as `ZRANGE` counts them) of a
/// per-element sorted set of `count` members, read from its score index.
///
/// Only the window is decoded. The records before it are stepped over from
/// the front of the index, or the records after it from the back, whichever
/// are fewer.
fn index_range(
    key: &str,
    mut scan: PartScan<'_>,
    count: u64,
    start: i64,
    stop: i64,
    with_scores: bool,
) -> Result<Response> {
    let count = usize::try_from(count).map_err(|_| keys::corrupt_content(key, "the sorted set's count is too large"))?;
    let range = resolve_range(start, stop, count);
    if range.is_empty() {
        return Ok(Response::Array(Vec::new()));
    }
    let ended_early = || keys::corrupt_content(key, "the sorted set's score index has fewer records than its header counts");
    let entry = |scan: &PartScan<'_>| -> Result<(u64, Vec<u8>)> {
        let (suffix, _) = scan.current()?.ok_or_else(ended_early)?;
        let (score8, member) = index_entry(suffix).map_err(|reason| keys::corrupt_content(key, reason))?;
        Ok((score8, member.to_vec()))
    };
    // The length is bounded by the header's count, which a corrupt header
    // could make anything: it is a hint for the allocation only.
    let mut window: Vec<(u64, Vec<u8>)> = Vec::with_capacity(range.len().min(1 << 16));
    let after = count - range.end;
    if range.start <= after {
        scan.first();
        for _ in 0..range.start {
            scan.current()?.ok_or_else(ended_early)?;
            scan.next();
        }
        for _ in 0..range.len() {
            window.push(entry(&scan)?);
            scan.next();
        }
    } else {
        scan.last();
        for _ in 0..after {
            scan.current()?.ok_or_else(ended_early)?;
            scan.prev();
        }
        for _ in 0..range.len() {
            window.push(entry(&scan)?);
            scan.prev();
        }
        window.reverse();
    }
    range_reply(key, window.iter().map(|(score8, member)| (*score8, member.as_slice())), with_scores)
}

/// The score a stored one stands for.
fn score_of(key: &str, score8: u64) -> Result<f64> {
    decode_score(score8).ok_or_else(|| keys::corrupt_content(key, NOT_A_NUMBER))
}

/// The encoded score a walk over `range` begins at: the least one a score
/// of the range can have (`rev` false) or the greatest (`rev` true). `-0`
/// and `0` are one number with two encodings, `-0` first.
fn first_score8(range: &ScoreRange, rev: bool) -> Option<u64> {
    let end = if rev { range.max.value } else { range.min.value };
    encode_score(match (end == 0.0, rev) {
        (true, false) => -0.0,
        (true, true) => 0.0,
        (false, _) => end,
    })
}

impl V2Engine {
    /// Call `each` with every member of the sorted set at `key` whose
    /// score is in `range`, ascending by `(score, member)` or with `rev`
    /// descending, until it returns false. `stored` is what a command read
    /// at the key.
    fn each_in_range(
        &self,
        key: &str,
        stored: Option<Stored<'_, CountedBody>>,
        range: &ScoreRange,
        rev: bool,
        each: &mut dyn FnMut(u64, &[u8]) -> Result<bool>,
    ) -> Result<()> {
        match stored {
            None => Ok(()),
            Some(Stored::Inline(existing)) => {
                let entries = inline::decode_zset(existing.body).map_err(|e| keys::corrupt(key, e))?;
                let mut inside = Vec::with_capacity(entries.len());
                for &(score8, member) in &entries {
                    if range.contains(score_of(key, score8)?) {
                        inside.push((score8, member));
                    }
                }
                if rev {
                    inside.reverse();
                }
                for (score8, member) in inside {
                    if !each(score8, member)? {
                        break;
                    }
                }
                Ok(())
            }
            Some(Stored::PerElement { body, .. }) => {
                // The iterator is a consistent view of the index, and
                // nothing of the header but the collection ID is used.
                let Some(first) = first_score8(range, rev) else {
                    return Ok(());
                };
                let mut scan = self.scan(body.cid, PART_SCORE_INDEX);
                match (rev, first.checked_add(1)) {
                    (false, _) => scan.seek(&first.to_be_bytes()),
                    // The last record whose score is `first` or less lies
                    // just before the first key of the next score.
                    (true, Some(next)) => scan.seek_for_prev(&next.to_be_bytes()),
                    (true, None) => scan.last(),
                }
                while let Some((suffix, _)) = scan.current()? {
                    let (score8, member) = index_entry(suffix).map_err(|reason| keys::corrupt_content(key, reason))?;
                    let score = score_of(key, score8)?;
                    let (before, past) = if rev {
                        (range.ends_before(score), range.starts_after(score))
                    } else {
                        (range.starts_after(score), range.ends_before(score))
                    };
                    if past {
                        break;
                    }
                    if !before && !each(score8, member)? {
                        break;
                    }
                    if rev {
                        scan.prev();
                    } else {
                        scan.next();
                    }
                }
                Ok(())
            }
        }
    }

    /// `ZRANGEBYSCORE`, and with `rev` `ZREVRANGEBYSCORE`.
    pub(super) fn zrangebyscore(
        &self,
        key: &str,
        range: &ScoreRange,
        with_scores: bool,
        limit: Option<RangeLimit>,
        rev: bool,
        now: u64,
    ) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        // A wrong type is an error whatever the limit is.
        let stored = state.stored::<CountedBody>(key, ValueType::ZSet)?;
        let mut reply = Vec::new();
        if let Some((mut skip, count)) = RangeLimit::window(limit) {
            let mut taken = 0usize;
            self.each_in_range(key, stored, range, rev, &mut |score8, member| {
                if skip > 0 {
                    skip -= 1;
                    return Ok(true);
                }
                reply.push(bulk(key, member)?);
                if with_scores {
                    reply.push(score_text(key, score8)?);
                }
                taken += 1;
                Ok(taken < count)
            })?;
        }
        Ok(Outcome::reply(Response::Array(reply)))
    }

    /// `ZCOUNT`: the number of members whose score is in `range`.
    pub(super) fn zcount(&self, key: &str, range: &ScoreRange, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let stored = state.stored::<CountedBody>(key, ValueType::ZSet)?;
        let mut count = 0i64;
        self.each_in_range(key, stored, range, false, &mut |_, _| {
            count += 1;
            Ok(true)
        })?;
        Ok(Outcome::reply(Response::Integer(count)))
    }

    /// `ZREVRANGE`: `ZRANGE` counted from the highest score.
    pub(super) fn zrevrange(&self, key: &str, start: i64, stop: i64, with_scores: bool, now: u64) -> Result<Outcome> {
        // Position `i` from the top is position `-i - 1` from the bottom,
        // which is `!i`.
        let mut outcome = self.zrange(key, !stop, !start, with_scores, now)?;
        if let Response::Array(items) = &mut outcome.reply {
            items.reverse();
            if with_scores {
                // Each score is now before its member.
                for pair in items.chunks_exact_mut(2) {
                    pair.swap(0, 1);
                }
            }
        }
        Ok(outcome)
    }

    /// `ZRANK`: the number of members that `ZRANGE` puts before `member`,
    /// or nil if it is not a member.
    pub(super) fn zrank(&self, key: &str, member: &str, now: u64) -> Result<Outcome> {
        let inline_rank = |body: &[u8]| -> Result<Option<u64>> {
            let entries = inline::decode_zset(body).map_err(|e| keys::corrupt(key, e))?;
            Ok(entries.iter().position(|(_, stored)| *stored == member.as_bytes()).map(|rank| rank as u64))
        };
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let rank = match state.stored::<CountedBody>(key, ValueType::ZSet)? {
            None => None,
            Some(Stored::Inline(existing)) => inline_rank(existing.body)?,
            Some(Stored::PerElement { .. }) => {
                // The member's score says where its index record is, so the
                // two are read as of one moment.
                let view = self.view();
                let record = self.read_in(&view, key)?;
                let state = State::of(key, record.as_deref(), now)?;
                match state.stored::<CountedBody>(key, ValueType::ZSet)? {
                    None => None,
                    Some(Stored::Inline(existing)) => inline_rank(existing.body)?,
                    Some(Stored::PerElement { body, .. }) => {
                        let mut primary = self.scan_in(&view, body.cid, PART_MAIN);
                        primary.seek(member.as_bytes());
                        let score8 = match primary.current()? {
                            Some((suffix, value)) if suffix == member.as_bytes() => {
                                Some(primary_score(value).map_err(|reason| keys::corrupt_content(key, reason))?)
                            }
                            _ => None,
                        };
                        drop(primary);
                        match score8 {
                            None => None,
                            Some(score8) => {
                                let own = index_suffix(score8, member.as_bytes());
                                let mut index = self.scan_in(&view, body.cid, PART_SCORE_INDEX);
                                index.first();
                                let mut rank = 0u64;
                                loop {
                                    match index.current()? {
                                        Some((suffix, _)) if suffix < own.as_slice() => rank += 1,
                                        Some((suffix, _)) if suffix == own.as_slice() => break Some(rank),
                                        _ => {
                                            return Err(keys::corrupt_content(
                                                key,
                                                "a sorted-set member has no index record with its score",
                                            ))
                                        }
                                    }
                                    index.next();
                                }
                            }
                        }
                    }
                }
            }
        };
        Ok(Outcome::reply(match rank {
            Some(rank) => Response::Integer(i64::try_from(rank).unwrap_or(i64::MAX)),
            None => Response::Null,
        }))
    }

    /// The score of `member` in the sorted set at `key`, if it is one.
    fn score_at(&self, key: &str, member: &str, now: u64) -> Result<Option<u64>> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        match state.stored::<CountedBody>(key, ValueType::ZSet)? {
            None => Ok(None),
            Some(Stored::Inline(existing)) => {
                let entries = inline::decode_zset(existing.body).map_err(|e| keys::corrupt(key, e))?;
                Ok(entries.iter().find(|(_, stored)| *stored == member.as_bytes()).map(|&(score8, _)| score8))
            }
            Some(Stored::PerElement { body, .. }) => self.stored_score(key, body.cid, member.as_bytes()),
        }
    }

    /// `ZINCRBY`: add `delta` to the score of `member`, which counts as 0
    /// if the sorted set or the member does not exist, and store the sum
    /// as `ZADD` stores a score. The reply is the sum. A sum that is not a
    /// number (`inf` plus `-inf`) is an error and changes nothing.
    pub(super) fn zincrby(&self, key: &str, delta: f64, member: &str, now: u64) -> Result<Outcome> {
        let current = match self.score_at(key, member, now)? {
            Some(score8) => score_of(key, score8)?,
            None => 0.0,
        };
        let score = current + delta;
        if score.is_nan() {
            return Ok(Outcome::reply(Response::Error(SCORE_IS_NAN.to_string())));
        }
        // `-0` is `0`, as for `ZADD`.
        let score = if score == 0.0 { 0.0 } else { score };
        let mut outcome = self.zadd(key, &[(score, member.to_string())], now)?;
        outcome.reply = Response::String(Some(score.to_string()));
        Ok(outcome)
    }

    /// Add to `changes` the records that make `entries` (ascending by
    /// `(score, member)`, each member once) the sorted set at `key`: one
    /// inline header, or, above the thresholds, a per-element header, its
    /// directory record and a primary and an index record per member.
    /// `changes` must already hold the removal of whatever the sorted set
    /// replaces.
    fn store_zset(&self, changes: &mut Changes, key: &str, expiry_ms: Option<u64>, entries: &[(u64, &[u8])]) -> Result<()> {
        let record = zset_record(expiry_ms, entries);
        if self.fits_inline(entries.len(), record.len()) {
            changes.put_header(key, &record);
            return Ok(());
        }
        let cid = self.new_collection(changes, key)?;
        changes.put_header(key, &zset_header(expiry_ms, cid, entries.len() as u64));
        for &(score8, member) in entries {
            changes.put_element(cid, PART_MAIN, member, &score8.to_be_bytes());
            changes.put_element(cid, PART_SCORE_INDEX, &index_suffix(score8, member), &[]);
        }
        Ok(())
    }

    /// The score of `member` in the per-element sorted set `cid`, if it is
    /// a member: one read of its primary record.
    fn stored_score(&self, key: &str, cid: u64, member: &[u8]) -> Result<Option<u64>> {
        match self.element(cid, PART_MAIN, member)? {
            Some(value) => Ok(Some(primary_score(&value).map_err(|reason| keys::corrupt_content(key, reason))?)),
            None => Ok(None),
        }
    }

    /// `ZADD` applies its pairs in order, so a member named twice gets the
    /// last score. The reply counts the members the set did not hold.
    pub(super) fn zadd(&self, key: &str, members: &[(f64, String)], now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (stored, stale) = state.stored_for_write::<CountedBody>(key, ValueType::ZSet)?;

        // The score each named member ends up with.
        let mut wanted: BTreeMap<&[u8], u64> = BTreeMap::new();
        for (score, member) in members {
            // The executor refuses NaN before an engine runs.
            let score8 = encode_score(*score).ok_or_else(|| DiskDBError::Command(NOT_A_FLOAT.to_string()))?;
            wanted.insert(member.as_bytes(), score8);
        }

        let (old, expiry_ms) = match stored {
            Some(Stored::PerElement { body, expiry_ms }) => {
                // One point read per distinct member. A new member gets its
                // two records; a changed score moves the index record; an
                // unchanged score writes nothing.
                let mut changes = Changes::new();
                let mut added = 0u64;
                for (member, score8) in wanted {
                    match self.stored_score(key, body.cid, member)? {
                        Some(old_score8) if old_score8 == score8 => continue,
                        Some(old_score8) => {
                            changes.delete_element(body.cid, PART_SCORE_INDEX, &index_suffix(old_score8, member));
                        }
                        None => added += 1,
                    }
                    changes.put_element(body.cid, PART_SCORE_INDEX, &index_suffix(score8, member), &[]);
                    changes.put_element(body.cid, PART_MAIN, member, &score8.to_be_bytes());
                }
                if added > 0 {
                    changes.put_header(key, &zset_header(expiry_ms, body.cid, body.count.saturating_add(added)));
                }
                return Ok(changes.into_outcome(Response::Integer(added as i64)));
            }
            Some(Stored::Inline(existing)) => {
                (inline::decode_zset(existing.body).map_err(|e| keys::corrupt(key, e))?, existing.expiry_ms)
            }
            None => (Vec::new(), None),
        };

        // Stored entries of the named members go; the rest stay in order.
        let mut kept: Vec<(u64, &[u8])> = Vec::with_capacity(old.len());
        let mut already_present = 0;
        let mut changed = false;
        for &(score8, member) in &old {
            match wanted.get(member) {
                Some(new_score8) => {
                    already_present += 1;
                    changed |= *new_score8 != score8;
                }
                None => kept.push((score8, member)),
            }
        }
        let added = wanted.len() - already_present;
        let reply = Response::Integer(added as i64);
        // A key is created even when no member was given, as in format 1.
        if added == 0 && !changed && stored.is_some() {
            return Ok(Outcome::reply(reply));
        }

        // Merge the entries that stay with the new ones, both ascending.
        let mut new: Vec<(u64, &[u8])> = wanted.into_iter().map(|(member, score8)| (score8, member)).collect();
        new.sort_unstable();
        let mut merged: Vec<(u64, &[u8])> = Vec::with_capacity(kept.len() + new.len());
        let mut kept = kept.into_iter().peekable();
        for entry in new {
            while let Some(smaller) = kept.next_if(|kept| *kept < entry) {
                merged.push(smaller);
            }
            merged.push(entry);
        }
        merged.extend(kept);
        let mut changes = Changes::replacing(key, stale);
        self.store_zset(&mut changes, key, expiry_ms, &merged)?;
        Ok(changes.into_outcome(reply))
    }

    /// A sorted set that becomes empty is deleted.
    pub(super) fn zrem(&self, key: &str, members: &[String], now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (stored, stale) = state.stored_for_write::<CountedBody>(key, ValueType::ZSet)?;
        let unwanted = sorted_distinct(members);
        let existing = match stored {
            // Nothing to remove from; an expired record goes.
            None => return Ok(write_outcome(key, stale, Response::Integer(0), Change::None)),
            Some(Stored::PerElement { body, expiry_ms }) => {
                let mut changes = Changes::new();
                let mut removed = 0u64;
                for member in unwanted {
                    if let Some(score8) = self.stored_score(key, body.cid, member)? {
                        changes.delete_element(body.cid, PART_MAIN, member);
                        changes.delete_element(body.cid, PART_SCORE_INDEX, &index_suffix(score8, member));
                        removed += 1;
                    }
                }
                if removed >= body.count {
                    // Both records of every member were deleted above.
                    changes.end_collection(key);
                } else if removed > 0 {
                    changes.put_header(key, &zset_header(expiry_ms, body.cid, body.count - removed));
                }
                return Ok(changes.into_outcome(Response::Integer(removed as i64)));
            }
            Some(Stored::Inline(existing)) => existing,
        };
        let old = inline::decode_zset(existing.body).map_err(|e| keys::corrupt(key, e))?;
        let kept: Vec<(u64, &[u8])> =
            old.iter().copied().filter(|(_, member)| unwanted.binary_search(member).is_err()).collect();
        let reply = Response::Integer((old.len() - kept.len()) as i64);
        let mut changes = Changes::new();
        if kept.is_empty() {
            changes.delete_header(key);
        } else if kept.len() != old.len() {
            self.store_zset(&mut changes, key, existing.expiry_ms, &kept)?;
        }
        Ok(changes.into_outcome(reply))
    }

    pub(super) fn zrange(&self, key: &str, start: i64, stop: i64, with_scores: bool, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let reply = match state.stored::<CountedBody>(key, ValueType::ZSet)? {
            None => Response::Array(Vec::new()),
            Some(Stored::Inline(existing)) => inline_range(key, &existing, start, stop, with_scores)?,
            Some(Stored::PerElement { .. }) => {
                // The window is placed with the header's count, so the count
                // and the index records must be of the same moment: read the
                // header again through a snapshot and scan through it too.
                let view = self.view();
                let record = self.read_in(&view, key)?;
                let state = State::of(key, record.as_deref(), now)?;
                match state.stored::<CountedBody>(key, ValueType::ZSet)? {
                    None => Response::Array(Vec::new()),
                    Some(Stored::Inline(existing)) => inline_range(key, &existing, start, stop, with_scores)?,
                    Some(Stored::PerElement { body, .. }) => {
                        let scan = self.scan_in(&view, body.cid, PART_SCORE_INDEX);
                        index_range(key, scan, body.count, start, stop, with_scores)?
                    }
                }
            }
        };
        Ok(Outcome::reply(reply))
    }

    pub(super) fn zscore(&self, key: &str, member: &str, now: u64) -> Result<Outcome> {
        let score8 = self.score_at(key, member, now)?;
        Ok(Outcome::reply(match score8 {
            Some(score8) => score_text(key, score8)?,
            None => Response::Null,
        }))
    }

    pub(super) fn zcard(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let count = match state.stored::<CountedBody>(key, ValueType::ZSet)? {
            None => 0,
            Some(Stored::Inline(existing)) => {
                inline::decode_zset(existing.body).map_err(|e| keys::corrupt(key, e))?.len() as u64
            }
            // The header's count is exact; nothing is scanned.
            Some(Stored::PerElement { body, .. }) => body.count,
        };
        Ok(Outcome::reply(Response::Integer(count as i64)))
    }

    /// `Storage::get` on a sorted set: the whole value under `header`.
    pub(super) fn whole_zset(&self, key: &str, header: &Header<'_>) -> Result<DataType> {
        let not_a_number = || keys::corrupt_content(key, NOT_A_NUMBER);
        let mut zset = BTreeMap::new();
        match header.per_element().map_err(|e| keys::corrupt(key, e))? {
            None => {
                let entries = inline::decode_zset(header.body).map_err(|e| keys::corrupt(key, e))?;
                for (score8, member) in entries {
                    zset.insert(text(key, member)?, decode_score(score8).ok_or_else(not_a_number)?);
                }
            }
            Some(PerElementBody::Counted(body)) => {
                let mut scan = self.scan(body.cid, PART_MAIN);
                scan.first();
                while let Some((member, value)) = scan.current()? {
                    let score8 = primary_score(value).map_err(|reason| keys::corrupt_content(key, reason))?;
                    zset.insert(text(key, member)?, decode_score(score8).ok_or_else(not_a_number)?);
                    scan.next();
                }
            }
            Some(_) => return Err(keys::corrupt_content(key, "the per-element body is not the one its type has")),
        }
        Ok(DataType::SortedSet(zset))
    }

    /// `Storage::set` with a sorted set: add to `changes` the records that
    /// make `zset` the value at `key`, inline or per-element by the
    /// thresholds. `changes` already holds the removal of whatever the
    /// sorted set replaces.
    pub(super) fn store_whole_zset(&self, changes: &mut Changes, key: &str, zset: &BTreeMap<String, f64>) -> Result<()> {
        let mut sorted: Vec<(u64, &[u8])> = Vec::with_capacity(zset.len());
        for (member, score) in zset {
            let score8 = encode_score(*score).ok_or_else(|| {
                DiskDBError::Database(format!("Storage format 2 cannot store a NaN score (member {:?})", member))
            })?;
            sorted.push((score8, member.as_bytes()));
        }
        sorted.sort_unstable();
        self.store_zset(changes, key, None, &sorted)
    }
}

/// Checks the element records of a per-element sorted set: the primary
/// records (part `00`, member to score) and the index records (part `01`,
/// score then member, empty value) are in exact one-to-one correspondence,
/// every score is a number, and there are as many members as the header
/// says.
///
/// The records arrive in key order, so every primary record comes before
/// the first index record. The primaries are remembered, and each index
/// record is held against its member's.
pub(super) struct ZSetChecker {
    expected: u64,
    primaries: u64,
    /// The score of every member with a readable primary record, and
    /// whether the index record with that score has been seen.
    members: HashMap<Vec<u8>, (u64, bool)>,
}

pub(super) fn element_checker(body: &PerElementBody) -> Option<Box<dyn ElementChecker>> {
    match body {
        PerElementBody::Counted(body) => {
            Some(Box::new(ZSetChecker { expected: body.count, primaries: 0, members: HashMap::new() }))
        }
        _ => None,
    }
}

impl ElementChecker for ZSetChecker {
    fn element(&mut self, part: u8, suffix: &[u8], value: &[u8], problems: &mut Vec<String>) {
        match part {
            PART_MAIN => {
                self.primaries += 1;
                match primary_score(value) {
                    Ok(score8) => {
                        self.members.insert(suffix.to_vec(), (score8, false));
                    }
                    Err(reason) => problems.push(format!("member {:02x?}: {} (value {:02x?})", suffix, reason, value)),
                }
            }
            PART_SCORE_INDEX => {
                if !value.is_empty() {
                    problems.push(format!(
                        "index record {:02x?} has a value of {} bytes; an index record's value is empty",
                        suffix,
                        value.len()
                    ));
                }
                let (score8, member) = match index_entry(suffix) {
                    Ok(entry) => entry,
                    Err(reason) => {
                        problems.push(format!("index record {:02x?}: {}", suffix, reason));
                        return;
                    }
                };
                match self.members.get_mut(member) {
                    Some((primary, matched)) if *primary == score8 => *matched = true,
                    Some((primary, _)) => problems.push(format!(
                        "member {:02x?} has an index record with the score {:016x} but its own record holds {:016x}",
                        member, score8, primary
                    )),
                    None => problems.push(format!(
                        "an index record with the score {:016x} names member {:02x?}, which has no record of its own",
                        score8, member
                    )),
                }
            }
            other => problems.push(format!(
                "a record in part {:#04x}, which a sorted set does not have (suffix {:02x?})",
                other, suffix
            )),
        }
    }

    fn finish(&mut self, problems: &mut Vec<String>) {
        if self.primaries != self.expected {
            problems.push(format!("the header counts {} members but {} member records exist", self.expected, self.primaries));
        }
        let mut missing: Vec<&Vec<u8>> =
            self.members.iter().filter(|(_, (_, matched))| !matched).map(|(member, _)| member).collect();
        missing.sort_unstable();
        for member in missing {
            problems.push(format!("member {:02x?} has no index record with its score", member));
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
        let outcome = engine.plan(Request::parse(line).unwrap(), 0).unwrap();
        let operations = outcome.batch.as_ref().map_or(0, |batch| batch.len());
        if let Some(batch) = outcome.batch {
            assert!(operations > 0, "{}: an empty batch", line);
            engine.apply(batch, outcome.effects).await.unwrap();
        }
        (outcome.reply, operations)
    }

    /// What each command on a per-element sorted set writes: only the
    /// records of the members it changes, and the header when the count
    /// changes.
    #[tokio::test]
    async fn a_command_writes_only_the_records_of_the_members_it_changes() {
        let dir = TempDir::new().unwrap();
        let options = StorageOptions {
            new_database_format: 2,
            sync_mode: SyncMode::No,
            inline_max_entries: 2,
            ..StorageOptions::default()
        };
        let storage = RocksDBStorage::with_options(dir.path().join("db"), &options).unwrap();
        let int = Response::Integer;
        // Conversion: the directory record, the header, and a primary and
        // an index record for each of the three members.
        assert_eq!(run(&storage, "ZADD z 1 a 2 b").await, (int(2), 1));
        assert_eq!(run(&storage, "ZADD z 3 c").await, (int(1), 8));
        // An unchanged score: no batch at all.
        assert_eq!(run(&storage, "ZADD z 1 a").await, (int(0), 0));
        assert_eq!(run(&storage, "ZADD z 1 a 2 b 3 c").await, (int(0), 0));
        // -0 and 0 are different scores.
        assert_eq!(run(&storage, "ZADD z 0 a").await, (int(0), 3));
        assert_eq!(run(&storage, "ZADD z -0 a").await, (int(0), 3));
        assert_eq!(run(&storage, "ZADD z -0 a").await, (int(0), 0));
        // A changed score: delete the old index record, put the new one,
        // put the primary. The header is not written.
        assert_eq!(run(&storage, "ZADD z 5 b 3 c").await, (int(0), 3));
        // A new member: its two records and the header.
        assert_eq!(run(&storage, "ZADD z 9 d").await, (int(1), 3));
        // Both at once, with an unchanged member between them.
        assert_eq!(run(&storage, "ZADD z 6 b 3 c 1 e").await, (int(1), 6));
        // Removal: two deletes per member that is there, and the header.
        assert_eq!(run(&storage, "ZREM z nobody").await, (int(0), 0));
        assert_eq!(run(&storage, "ZREM z a nobody b").await, (int(2), 5));
        // The last members: their records, the header and the directory record.
        assert_eq!(run(&storage, "ZREM z c d e").await, (int(3), 8));
        assert_eq!(run(&storage, "ZCARD z").await, (int(0), 0));
        // Reads write nothing.
        run(&storage, "ZADD z 1 a 2 b 3 c").await;
        for line in ["ZRANGE z 0 -1 WITHSCORES", "ZRANGE z -1 -1", "ZSCORE z a", "ZCARD z"] {
            assert_eq!(run(&storage, line).await.1, 0, "{}", line);
        }
        assert!(storage.check().unwrap().unwrap().is_clean());
    }
}

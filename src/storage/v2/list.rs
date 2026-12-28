//! List commands: `LPUSH`, `RPUSH`, `LPOP`, `RPOP`, `LRANGE`, `LLEN`,
//! `LINDEX`, `LTRIM`.
//!
//! | Encoding | Layout |
//! |---|---|
//! | inline | the header's body holds every item, head first |
//! | per-element | the header's body is `cid, head, tail`; the item at index `i` is the record `00 01 cid 00 position` with `position = head + i` (eight bytes, big-endian) and the item as its value |
//!
//! The items of a per-element list occupy the positions `head..tail`
//! without a gap. A list that is converted starts at position 2^63, so that
//! it can grow by 2^63 items at either end; `LPUSH` lowers `head`, `RPUSH`
//! raises `tail`, `LPOP` raises `head` and `RPOP` lowers `tail`, and each of
//! them reads and writes only the header and the records of the items it
//! pushes or pops. Positions are never renumbered. A push that would move
//! `head` below 0 or `tail` above `u64::MAX` is refused and writes nothing.
//!
//! `LLEN` is `tail - head`, from the header alone. `LRANGE` reads the header
//! and the items through one snapshot, seeks to the first position it wants
//! and reads only the window: a pop that runs beside it can make it see the
//! list before or after the pop, never a window that is short or shifted.
//! `LINDEX` is the same with a window of one item. `LTRIM` deletes the
//! records of the items it drops, one by one from each end, and moves
//! `head` and `tail`; a trim that keeps nothing removes the list with one
//! range delete.

use super::changes::{Changes, Leftover};
use super::check::ElementChecker;
use super::codec::{bstr_len, put_bstr, put_varint, varint_len};
use super::elements::PartScan;
use super::header::{begin_record, per_element_record, Encoding, Header, ListBody, PerElementBody, ValueType};
use super::keys::PART_MAIN;
use super::{bulk, inline, keys, resolve_range, text, write_outcome, Change, Outcome, State, Stored, V2Engine};
use crate::data_types::DataType;
use crate::error::{DiskDBError, Result};
use crate::protocol::Response;

/// Which end of a list a command works on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    Head,
    Tail,
}

/// The position of the first item of a list when it is converted to the
/// per-element encoding: the middle of the position space.
pub(super) const FIRST_POSITION: u64 = 1 << 63;

/// The error text of a push that has no position left at its end of the
/// list.
pub(super) const POSITIONS_EXHAUSTED: &str = "List position space exhausted";

/// A list record made of a count and already-encoded entries.
fn list_record(expiry_ms: Option<u64>, count: usize, parts: &[&[u8]]) -> Vec<u8> {
    let size: usize = parts.iter().map(|part| part.len()).sum();
    let mut record = begin_record(ValueType::List, Encoding::Inline, false, expiry_ms, size + 10);
    put_varint(&mut record, count as u64);
    for part in parts {
        record.extend_from_slice(part);
    }
    record
}

fn list_header(expiry_ms: Option<u64>, body: ListBody) -> Vec<u8> {
    per_element_record(ValueType::List, expiry_ms, &PerElementBody::List(body))
}

/// The number of items of a per-element list. The header decoder has
/// already refused `tail <= head`; a length no reply can carry is refused
/// here, so that no index arithmetic downstream can overflow.
fn list_len(key: &str, body: &ListBody) -> Result<u64> {
    match body.tail.checked_sub(body.head) {
        Some(len) if len >= 1 && len <= i64::MAX as u64 => Ok(len),
        _ => Err(keys::corrupt_content(key, "the list header's head and tail are not those of a list")),
    }
}

fn missing_item(key: &str) -> DiskDBError {
    keys::corrupt_content(key, "an item the list header counts is missing")
}

/// The items `start..=stop` (Redis indexes) of an inline list body.
fn inline_window(key: &str, body: &[u8], start: i64, stop: i64) -> Result<Vec<String>> {
    let items = inline::decode_list(body).map_err(|e| keys::corrupt(key, e))?;
    items[resolve_range(start, stop, items.len())].iter().map(|item| text(key, item)).collect()
}

/// The items `start..=stop` (Redis indexes) of the per-element list `body`,
/// read with `scan`: one seek to the first position wanted, then one step
/// per item. Every record must be at exactly the position expected.
fn element_window(mut scan: PartScan<'_>, key: &str, body: &ListBody, start: i64, stop: i64) -> Result<Vec<String>> {
    let len = list_len(key, body)?;
    let range = resolve_range(start, stop, usize::try_from(len).unwrap_or(usize::MAX));
    // The length is a hint for the allocation only, and a corrupt header
    // must not drive it.
    let mut items = Vec::with_capacity(range.len().min(1 << 16));
    if range.is_empty() {
        return Ok(items);
    }
    // `range` lies inside `0..len`, so no position passes `tail`.
    let mut position = body.head + range.start as u64;
    scan.seek(&position.to_be_bytes());
    for _ in range {
        match scan.current()? {
            Some((suffix, value)) if suffix == position.to_be_bytes() => items.push(text(key, value)?),
            _ => return Err(missing_item(key)),
        }
        scan.next();
        position += 1;
    }
    Ok(items)
}

fn array(items: Vec<String>) -> Outcome {
    Outcome::reply(Response::Array(items.into_iter().map(|item| Response::String(Some(item))).collect()))
}

impl V2Engine {
    /// Add to `changes` the records that make `items` (head first, `count`
    /// of them, already encoded as the inline record `record`) the list at
    /// `key`: that record, or, above the thresholds, a per-element header,
    /// its directory record and one record per item. `changes` must already
    /// hold the removal of whatever the list replaces.
    fn store_list<'a>(
        &self,
        changes: &mut Changes,
        key: &str,
        expiry_ms: Option<u64>,
        record: &[u8],
        count: usize,
        items: &mut dyn Iterator<Item = &'a [u8]>,
    ) -> Result<()> {
        if self.fits_inline(count, record.len()) {
            changes.put_header(key, record);
            return Ok(());
        }
        let cid = self.new_collection(changes, key)?;
        let mut tail = FIRST_POSITION;
        for item in items {
            changes.put_element(cid, PART_MAIN, &tail.to_be_bytes(), item);
            tail += 1;
        }
        debug_assert_eq!(tail - FIRST_POSITION, count as u64);
        changes.put_header(key, &list_header(expiry_ms, ListBody { cid, head: FIRST_POSITION, tail }));
        Ok(())
    }

    /// `LPUSH` puts each value at the head in turn, so the last value given
    /// ends up first. `RPUSH` appends them in the order given.
    pub(super) fn push(&self, key: &str, values: &[String], end: End, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (stored, stale) = state.stored_for_write::<ListBody>(key, ValueType::List)?;
        let existing = match stored {
            Some(Stored::PerElement { body, expiry_ms }) => return self.push_elements(key, body, expiry_ms, values, end),
            Some(Stored::Inline(existing)) => Some(existing),
            None => None,
        };
        // The stored entries, decoded and still encoded.
        let (old_items, old_entries, expiry_ms) = match existing {
            Some(existing) => {
                let items = inline::decode_list(existing.body).map_err(|e| keys::corrupt(key, e))?;
                let entries = &existing.body[varint_len(items.len() as u64)..];
                (items, entries, existing.expiry_ms)
            }
            None => (Vec::new(), &[][..], None),
        };
        let mut new_entries = Vec::with_capacity(values.iter().map(|value| bstr_len(value.len())).sum());
        match end {
            End::Head => values.iter().rev().for_each(|value| put_bstr(&mut new_entries, value.as_bytes())),
            End::Tail => values.iter().for_each(|value| put_bstr(&mut new_entries, value.as_bytes())),
        }
        let count = old_items.len() + values.len();
        let record = match end {
            End::Head => list_record(expiry_ms, count, &[&new_entries, old_entries]),
            End::Tail => list_record(expiry_ms, count, &[old_entries, &new_entries]),
        };
        let mut changes = Changes::replacing(key, stale);
        let old = old_items.iter().copied();
        match end {
            End::Head => {
                let mut items = values.iter().rev().map(|value| value.as_bytes()).chain(old);
                self.store_list(&mut changes, key, expiry_ms, &record, count, &mut items)?;
            }
            End::Tail => {
                let mut items = old.chain(values.iter().map(|value| value.as_bytes()));
                self.store_list(&mut changes, key, expiry_ms, &record, count, &mut items)?;
            }
        }
        Ok(changes.into_outcome(Response::Integer(count as i64)))
    }

    /// A push to a per-element list: one record per value and the header.
    fn push_elements(
        &self,
        key: &str,
        mut body: ListBody,
        expiry_ms: Option<u64>,
        values: &[String],
        end: End,
    ) -> Result<Outcome> {
        let room = match end {
            End::Head => body.head,
            End::Tail => u64::MAX - body.tail,
        };
        if values.len() as u64 > room {
            // Nothing is written: a list is never left half pushed.
            return Err(DiskDBError::Database(POSITIONS_EXHAUSTED.to_string()));
        }
        let mut changes = Changes::new();
        for value in values {
            match end {
                End::Head => {
                    body.head -= 1;
                    changes.put_element(body.cid, PART_MAIN, &body.head.to_be_bytes(), value.as_bytes());
                }
                End::Tail => {
                    changes.put_element(body.cid, PART_MAIN, &body.tail.to_be_bytes(), value.as_bytes());
                    body.tail += 1;
                }
            }
        }
        let len = list_len(key, &body)?;
        if !values.is_empty() {
            changes.put_header(key, &list_header(expiry_ms, body));
        }
        Ok(changes.into_outcome(Response::Integer(len as i64)))
    }

    /// `LPOP` and `RPOP`. A list that becomes empty is deleted.
    pub(super) fn pop(&self, key: &str, end: End, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (stored, stale) = state.stored_for_write::<ListBody>(key, ValueType::List)?;
        let existing = match stored {
            None => return Ok(write_outcome(key, stale, Response::Null, Change::None)),
            Some(Stored::PerElement { body, expiry_ms }) => return self.pop_element(key, body, expiry_ms, end),
            Some(Stored::Inline(existing)) => existing,
        };
        let items = inline::decode_list(existing.body).map_err(|e| keys::corrupt(key, e))?;
        let popped = match end {
            End::Head => items.first(),
            End::Tail => items.last(),
        };
        let Some(popped) = popped else {
            // An empty list can be stored through `Storage::set`.
            return Ok(Outcome::reply(Response::Null));
        };
        let reply = bulk(key, popped)?;
        if items.len() == 1 {
            return Ok(write_outcome(key, stale, reply, Change::Delete));
        }
        let entries = &existing.body[varint_len(items.len() as u64)..];
        let popped_len = bstr_len(popped.len());
        let (rest, rest_items) = match end {
            End::Head => (&entries[popped_len..], &items[1..]),
            End::Tail => (&entries[..entries.len() - popped_len], &items[..items.len() - 1]),
        };
        let record = list_record(existing.expiry_ms, rest_items.len(), &[rest]);
        // The list was written inline; it is still stored by today's
        // thresholds, like every other write.
        let mut changes = Changes::new();
        self.store_list(&mut changes, key, existing.expiry_ms, &record, rest_items.len(), &mut rest_items.iter().copied())?;
        Ok(changes.into_outcome(reply))
    }

    /// A pop from a per-element list: one point read, then the item's
    /// record deleted and the header moved, or, when it was the last item,
    /// the header and the directory record deleted.
    fn pop_element(&self, key: &str, mut body: ListBody, expiry_ms: Option<u64>, end: End) -> Result<Outcome> {
        let position = match end {
            End::Head => body.head,
            // The header decoder guarantees `tail > head`.
            End::Tail => body.tail.checked_sub(1).ok_or_else(|| missing_item(key))?,
        };
        let suffix = position.to_be_bytes();
        let reply = match self.element(body.cid, PART_MAIN, &suffix)? {
            Some(item) => bulk(key, &item)?,
            None => return Err(missing_item(key)),
        };
        let mut changes = Changes::new();
        changes.delete_end_element(body.cid, PART_MAIN, &suffix);
        match end {
            End::Head => body.head += 1,
            End::Tail => body.tail = position,
        }
        if body.head >= body.tail {
            changes.end_collection(key);
        } else {
            changes.put_header(key, &list_header(expiry_ms, body));
        }
        Ok(changes.into_outcome(reply))
    }

    /// `LPOP key count` and `RPOP key count`: up to `count` items from one
    /// end, in the order they are popped (`RPOP`: the last item first), as
    /// an array; nil if there is no list. A count of 0 pops nothing and
    /// replies with an empty array. A list that becomes empty is deleted.
    pub(super) fn pop_many(&self, key: &str, end: End, count: usize, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (stored, stale) = state.stored_for_write::<ListBody>(key, ValueType::List)?;
        let existing = match stored {
            None => return Ok(write_outcome(key, stale, Response::Null, Change::None)),
            Some(Stored::PerElement { body, expiry_ms }) => return self.pop_elements(key, body, expiry_ms, end, count),
            Some(Stored::Inline(existing)) => existing,
        };
        let items = inline::decode_list(existing.body).map_err(|e| keys::corrupt(key, e))?;
        let take = count.min(items.len());
        let popped: Vec<&[u8]> = match end {
            End::Head => items[..take].to_vec(),
            End::Tail => items[items.len() - take..].iter().rev().copied().collect(),
        };
        let reply = Response::Array(popped.iter().map(|item| bulk(key, item)).collect::<Result<Vec<Response>>>()?);
        if take == 0 {
            return Ok(Outcome::reply(reply));
        }
        if take == items.len() {
            return Ok(write_outcome(key, stale, reply, Change::Delete));
        }
        let entries = &existing.body[varint_len(items.len() as u64)..];
        let popped_len: usize = popped.iter().map(|item| bstr_len(item.len())).sum();
        let (rest, rest_items) = match end {
            End::Head => (&entries[popped_len..], &items[take..]),
            End::Tail => (&entries[..entries.len() - popped_len], &items[..items.len() - take]),
        };
        let record = list_record(existing.expiry_ms, rest_items.len(), &[rest]);
        let mut changes = Changes::new();
        self.store_list(&mut changes, key, existing.expiry_ms, &record, rest_items.len(), &mut rest_items.iter().copied())?;
        Ok(changes.into_outcome(reply))
    }

    /// [`V2Engine::pop_many`] on a per-element list: one point read per
    /// item popped, then those records deleted and the header moved, or,
    /// when nothing is left, the header and the directory record deleted.
    fn pop_elements(&self, key: &str, mut body: ListBody, expiry_ms: Option<u64>, end: End, count: usize) -> Result<Outcome> {
        let len = list_len(key, &body)?;
        let take = len.min(count as u64);
        // The length is a hint for the allocation only.
        let mut reply = Vec::with_capacity(take.min(1 << 16) as usize);
        if take == 0 {
            return Ok(Outcome::reply(Response::Array(reply)));
        }
        let mut changes = Changes::new();
        for index in 0..take {
            // `take <= tail - head`, so no position leaves `head..tail`.
            let position = match end {
                End::Head => body.head + index,
                End::Tail => body.tail - 1 - index,
            };
            let suffix = position.to_be_bytes();
            match self.element(body.cid, PART_MAIN, &suffix)? {
                Some(item) => reply.push(bulk(key, &item)?),
                None => return Err(missing_item(key)),
            }
            changes.delete_end_element(body.cid, PART_MAIN, &suffix);
        }
        match end {
            End::Head => body.head += take,
            End::Tail => body.tail -= take,
        }
        if body.head >= body.tail {
            changes.end_collection(key);
        } else {
            changes.put_header(key, &list_header(expiry_ms, body));
        }
        Ok(changes.into_outcome(Response::Array(reply)))
    }

    /// The items `start..=stop` of the list at `key` as one snapshot of the
    /// database holds it: the header and the item records are read through
    /// the same snapshot, so the window is that of one moment even while
    /// pushes and pops run. A key that holds no list in the snapshot has no
    /// items. The snapshot is taken and released here.
    fn window_in_snapshot(&self, key: &str, start: i64, stop: i64, now: u64) -> Result<Vec<String>> {
        let view = self.view();
        let record = self.read_in(&view, key)?;
        let state = State::of(key, record.as_deref(), now)?;
        match state.stored::<ListBody>(key, ValueType::List)? {
            None => Ok(Vec::new()),
            Some(Stored::Inline(existing)) => inline_window(key, existing.body, start, stop),
            Some(Stored::PerElement { body, .. }) => {
                element_window(self.scan_in(&view, body.cid, PART_MAIN), key, &body, start, stop)
            }
        }
    }

    pub(super) fn lrange(&self, key: &str, start: i64, stop: i64, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let items = match state.stored::<ListBody>(key, ValueType::List)? {
            None => Vec::new(),
            Some(Stored::Inline(existing)) => inline_window(key, existing.body, start, stop)?,
            // The window is computed from the header's numbers, so the
            // header is read again together with the items.
            Some(Stored::PerElement { .. }) => self.window_in_snapshot(key, start, stop, now)?,
        };
        Ok(array(items))
    }

    /// `LINDEX`: the item at `index`, or nil outside the list.
    pub(super) fn lindex(&self, key: &str, index: i64, now: u64) -> Result<Outcome> {
        let inline_item = |body: &[u8]| -> Result<Response> {
            let items = inline::decode_list(body).map_err(|e| keys::corrupt(key, e))?;
            match crate::protocol::list_position(index, items.len() as u64) {
                Some(at) => bulk(key, items[at as usize]),
                None => Ok(Response::Null),
            }
        };
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let reply = match state.stored::<ListBody>(key, ValueType::List)? {
            None => Response::Null,
            Some(Stored::Inline(existing)) => inline_item(existing.body)?,
            Some(Stored::PerElement { .. }) => {
                // The item's position comes from the header's numbers, so
                // the header is read again together with the item, as for
                // `LRANGE`.
                let view = self.view();
                let record = self.read_in(&view, key)?;
                let state = State::of(key, record.as_deref(), now)?;
                match state.stored::<ListBody>(key, ValueType::List)? {
                    None => Response::Null,
                    Some(Stored::Inline(existing)) => inline_item(existing.body)?,
                    Some(Stored::PerElement { body, .. }) => {
                        match crate::protocol::list_position(index, list_len(key, &body)?) {
                            None => Response::Null,
                            Some(at) => {
                                let at = i64::try_from(at).map_err(|_| missing_item(key))?;
                                let scan = self.scan_in(&view, body.cid, PART_MAIN);
                                match element_window(scan, key, &body, at, at)?.pop() {
                                    Some(item) => Response::String(Some(item)),
                                    None => return Err(missing_item(key)),
                                }
                            }
                        }
                    }
                }
            }
        };
        Ok(Outcome::reply(reply))
    }

    /// `LTRIM`: keep the items `start..=stop` and remove the others. A
    /// list that keeps no item is deleted; one that keeps all of them is
    /// not written. The expiry time of the list stays.
    pub(super) fn ltrim(&self, key: &str, start: i64, stop: i64, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (stored, stale) = state.stored_for_write::<ListBody>(key, ValueType::List)?;
        let existing = match stored {
            // Nothing to trim; an expired record goes.
            None => return Ok(write_outcome(key, stale, Response::Ok, Change::None)),
            Some(Stored::PerElement { body, expiry_ms }) => {
                let len = list_len(key, &body)?;
                let range = resolve_range(start, stop, usize::try_from(len).unwrap_or(usize::MAX));
                if range.is_empty() {
                    let mut changes = Changes::replacing(key, Leftover::PerElement(body.cid));
                    changes.delete_header(key);
                    return Ok(changes.into_outcome(Response::Ok));
                }
                // `range` lies inside `0..len`, so no position passes `tail`.
                let kept = ListBody {
                    cid: body.cid,
                    head: body.head + range.start as u64,
                    tail: body.head + range.end as u64,
                };
                let mut changes = Changes::new();
                for position in (body.head..kept.head).chain(kept.tail..body.tail) {
                    changes.delete_end_element(body.cid, PART_MAIN, &position.to_be_bytes());
                }
                if kept.head != body.head || kept.tail != body.tail {
                    changes.put_header(key, &list_header(expiry_ms, kept));
                }
                return Ok(changes.into_outcome(Response::Ok));
            }
            Some(Stored::Inline(existing)) => existing,
        };
        let items = inline::decode_list(existing.body).map_err(|e| keys::corrupt(key, e))?;
        let range = resolve_range(start, stop, items.len());
        if range.len() == items.len() {
            // Also an empty list, which can be stored through `Storage::set`.
            return Ok(Outcome::reply(Response::Ok));
        }
        if range.is_empty() {
            return Ok(write_outcome(key, stale, Response::Ok, Change::Delete));
        }
        let kept = &items[range];
        let mut record = begin_record(ValueType::List, Encoding::Inline, false, existing.expiry_ms, 0);
        inline::encode_list(&mut record, kept.iter().copied());
        let mut changes = Changes::new();
        self.store_list(&mut changes, key, existing.expiry_ms, &record, kept.len(), &mut kept.iter().copied())?;
        Ok(changes.into_outcome(Response::Ok))
    }

    pub(super) fn llen(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let len = match state.stored::<ListBody>(key, ValueType::List)? {
            None => 0,
            Some(Stored::Inline(existing)) => {
                inline::decode_list(existing.body).map_err(|e| keys::corrupt(key, e))?.len() as u64
            }
            // The header's positions are exact; nothing is scanned.
            Some(Stored::PerElement { body, .. }) => list_len(key, &body)?,
        };
        Ok(Outcome::reply(Response::Integer(len as i64)))
    }

    /// `Storage::get` on a list: the whole value under `header`.
    pub(super) fn whole_list(&self, key: &str, header: &Header<'_>) -> Result<DataType> {
        let items = match header.per_element().map_err(|e| keys::corrupt(key, e))? {
            None => inline_window(key, header.body, 0, -1)?,
            Some(PerElementBody::List(_)) => self.window_in_snapshot(key, 0, -1, Self::system_now())?,
            Some(_) => return Err(keys::corrupt_content(key, "the per-element body is not the one its type has")),
        };
        Ok(DataType::List(items))
    }

    /// `Storage::set` with a list: add to `changes` the records that make
    /// `items` the value at `key`, inline or per-element by the thresholds.
    /// `changes` already holds the removal of whatever the list replaces.
    pub(super) fn store_whole_list(&self, changes: &mut Changes, key: &str, items: &[String]) -> Result<()> {
        let mut record = begin_record(ValueType::List, Encoding::Inline, false, None, 0);
        inline::encode_list(&mut record, items.iter().map(|item| item.as_bytes()));
        self.store_list(changes, key, None, &record, items.len(), &mut items.iter().map(|item| item.as_bytes()))
    }
}

/// Checks the element records of a per-element list: every record is an
/// item in part `00` whose suffix is an eight-byte position, every position
/// of `head..tail` has its record, and no record lies outside them. (A key
/// is stored once, so no position can have two records.)
pub(super) struct ListChecker {
    head: u64,
    tail: u64,
    /// The lowest position of `head..tail` not yet accounted for. Records
    /// arrive in key order, which is position order.
    next: u64,
    found: u64,
}

pub(super) fn element_checker(body: &PerElementBody) -> Option<Box<dyn ElementChecker>> {
    match body {
        PerElementBody::List(body) => {
            Some(Box::new(ListChecker { head: body.head, tail: body.tail, next: body.head, found: 0 }))
        }
        _ => None,
    }
}

impl ListChecker {
    /// Report the positions `self.next..upto` as missing.
    fn missing(&mut self, upto: u64, problems: &mut Vec<String>) {
        if upto > self.next {
            problems.push(format!(
                "{} list items are missing: positions {:#018x} up to but not including {:#018x} have no record",
                upto - self.next,
                self.next,
                upto
            ));
        }
    }
}

impl ElementChecker for ListChecker {
    fn element(&mut self, part: u8, suffix: &[u8], _value: &[u8], problems: &mut Vec<String>) {
        if part != PART_MAIN {
            problems.push(format!("a record in part {:#04x}, which a list does not have (suffix {:02x?})", part, suffix));
            return;
        }
        let Ok(position) = <[u8; 8]>::try_from(suffix) else {
            problems.push(format!("a list record whose suffix {:02x?} is not an eight-byte position", suffix));
            return;
        };
        let position = u64::from_be_bytes(position);
        if position < self.head || position >= self.tail {
            problems.push(format!(
                "a list item at position {:#018x}, outside the header's positions {:#018x} up to but not including {:#018x}",
                position, self.head, self.tail
            ));
            return;
        }
        self.found += 1;
        if position >= self.next {
            self.missing(position, problems);
            self.next = position + 1;
        }
    }

    fn finish(&mut self, problems: &mut Vec<String>) {
        self.missing(self.tail, problems);
        let expected = self.tail.saturating_sub(self.head);
        if self.found != expected {
            problems.push(format!("the header counts {} items but {} item records exist", expected, self.found));
        }
    }
}

/// What each list command reads and puts into its one `WriteBatch` when the
/// list is stored per element: a push or a pop touches the header and the
/// records of the items pushed or popped, whatever the length of the list.
#[cfg(test)]
mod tests {
    use super::super::keys::{collection_range, directory_key, element_key, NEXT_CID_KEY, PART_MAIN};
    use super::super::{Outcome, V2Engine};
    use super::{list_header, FIRST_POSITION, POSITIONS_EXHAUSTED};
    use crate::config::SyncMode;
    use crate::protocol::{Request, Response};
    use crate::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
    use crate::storage::v2::header::ListBody;
    use rocksdb::WriteBatch;
    use tempfile::TempDir;

    /// One operation of a batch.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Op {
        Put(Vec<u8>, Vec<u8>),
        Delete(Vec<u8>),
        DeleteRange(Vec<u8>, Vec<u8>),
    }

    /// Decode the serialized form of a batch: an 8-byte sequence number, a
    /// 4-byte count, then per operation a tag (`0` delete, `1` put, `0x0f`
    /// range delete) and one or two length-prefixed byte strings.
    fn operations(batch: &WriteBatch) -> Vec<Op> {
        let data = batch.data();
        let mut at = 12;
        let bytes = |at: &mut usize| -> Vec<u8> {
            let (mut len, mut shift) = (0usize, 0);
            loop {
                let byte = data[*at];
                *at += 1;
                len |= usize::from(byte & 0x7f) << shift;
                shift += 7;
                if byte & 0x80 == 0 {
                    break;
                }
            }
            *at += len;
            data[*at - len..*at].to_vec()
        };
        let mut ops = Vec::new();
        while at < data.len() {
            at += 1;
            ops.push(match data[at - 1] {
                0x00 => Op::Delete(bytes(&mut at)),
                0x01 => {
                    let key = bytes(&mut at);
                    Op::Put(key, bytes(&mut at))
                }
                0x0f => {
                    let from = bytes(&mut at);
                    Op::DeleteRange(from, bytes(&mut at))
                }
                other => panic!("unexpected record tag {:#x} in a batch", other),
            });
        }
        assert_eq!(ops.len(), batch.len());
        ops
    }

    struct Fixture {
        storage: RocksDBStorage,
        _dir: TempDir,
    }

    impl Fixture {
        /// A format-2 database in which a list of more than two items is
        /// stored per element.
        fn new() -> Fixture {
            let dir = TempDir::new().unwrap();
            let options = StorageOptions {
                new_database_format: 2,
                sync_mode: SyncMode::No,
                inline_max_entries: 2,
                inline_max_bytes: 4096,
                ..StorageOptions::default()
            };
            let storage = RocksDBStorage::with_options(dir.path().join("db"), &options).unwrap();
            Fixture { storage, _dir: dir }
        }

        fn engine(&self) -> &V2Engine {
            self.storage.v2_engine().expect("a format-2 database")
        }

        fn sequence(&self) -> u64 {
            self.engine().db.latest_sequence_number()
        }

        /// Plan a command without writing it. Planning writes nothing but a
        /// reservation of collection IDs.
        fn plan(&self, line: &str, now: u64) -> crate::error::Result<Outcome> {
            let request = Request::parse(line).unwrap();
            let reserved = self.engine().db.get(NEXT_CID_KEY).unwrap();
            let before = self.sequence();
            let outcome = self.engine().plan(request, now);
            let reservations = u64::from(self.engine().db.get(NEXT_CID_KEY).unwrap() != reserved);
            assert_eq!(self.sequence(), before + reservations, "planning {:?} wrote to the database", line);
            outcome
        }

        /// Plan a command, write its batch, and return the reply and the
        /// batch's operations.
        async fn run_at(&self, line: &str, now: u64) -> (Response, Vec<Op>) {
            let outcome = self.plan(line, now).unwrap();
            let ops = outcome.batch.as_ref().map(operations).unwrap_or_default();
            if let Some(batch) = outcome.batch {
                let before = self.sequence();
                self.engine().apply(batch, outcome.effects).await.unwrap();
                assert_eq!(self.sequence(), before + ops.len() as u64, "{:?}", line);
            }
            (outcome.reply, ops)
        }

        async fn run(&self, line: &str) -> (Response, Vec<Op>) {
            self.run_at(line, 0).await
        }
    }

    fn put(key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Op {
        Op::Put(key.as_ref().to_vec(), value.as_ref().to_vec())
    }

    fn delete(key: impl AsRef<[u8]>) -> Op {
        Op::Delete(key.as_ref().to_vec())
    }

    fn item(cid: u64, position: u64) -> Vec<u8> {
        element_key(cid, PART_MAIN, &position.to_be_bytes())
    }

    fn header(cid: u64, head: u64, tail: u64) -> Vec<u8> {
        list_header(None, ListBody { cid, head, tail })
    }

    fn text(value: &str) -> Response {
        Response::String(Some(value.to_string()))
    }

    const M: u64 = FIRST_POSITION;

    #[tokio::test]
    async fn a_push_or_pop_writes_only_the_header_and_the_items_it_moves() {
        let db = Fixture::new();
        // Inline: one record, the header.
        let (reply, ops) = db.run("RPUSH l a b").await;
        assert_eq!(reply, Response::Integer(2));
        assert_eq!(ops, [put("l", [0x21, 0x00, 0x02, 0x01, b'a', 0x01, b'b'])]);

        // The conversion: the directory record, every item, the header.
        let (reply, ops) = db.run("LPUSH l c").await;
        assert_eq!(reply, Response::Integer(3));
        assert_eq!(
            ops,
            [
                put(directory_key(b"l"), 1u64.to_be_bytes()),
                put(item(1, M), "c"),
                put(item(1, M + 1), "a"),
                put(item(1, M + 2), "b"),
                put("l", header(1, M, M + 3)),
            ]
        );

        // Pushes: one record per value and the header.
        let (reply, ops) = db.run("LPUSH l d e").await;
        assert_eq!(reply, Response::Integer(5));
        assert_eq!(ops, [put(item(1, M - 1), "d"), put(item(1, M - 2), "e"), put("l", header(1, M - 2, M + 3))]);
        let (reply, ops) = db.run("RPUSH l f g").await;
        assert_eq!(reply, Response::Integer(7));
        assert_eq!(ops, [put(item(1, M + 3), "f"), put(item(1, M + 4), "g"), put("l", header(1, M - 2, M + 5))]);

        // Pops: the item's delete and the header.
        let (reply, ops) = db.run("LPOP l").await;
        assert_eq!(reply, text("e"));
        assert_eq!(ops, [delete(item(1, M - 2)), put("l", header(1, M - 1, M + 5))]);
        let (reply, ops) = db.run("RPOP l").await;
        assert_eq!(reply, text("g"));
        assert_eq!(ops, [delete(item(1, M + 4)), put("l", header(1, M - 1, M + 4))]);

        // Reads write nothing.
        for line in ["LRANGE l 0 -1", "LRANGE l 1 2", "LLEN l"] {
            assert_eq!(db.run(line).await.1, [], "{}", line);
        }

        // The same on a long list: the batch does not grow with the list.
        let (_, ops) = db.run("RPUSH long a b c d e f g h").await;
        assert_eq!(ops.len(), 10);
        for round in 0..400 {
            assert_eq!(db.run(&format!("RPUSH long {0}a {0}b {0}c {0}d {0}e", round)).await.1.len(), 6);
        }
        assert_eq!(db.run("LLEN long").await.0, Response::Integer(2008));
        assert_eq!(db.run("RPUSH long x").await.1.len(), 2);
        assert_eq!(db.run("LPUSH long x").await.1.len(), 2);
        assert_eq!(db.run("LPOP long").await.1.len(), 2);
        assert_eq!(db.run("RPOP long").await.1.len(), 2);

        // The last item: its delete, then the header and the directory
        // record, and no range delete.
        for _ in 0..4 {
            db.run("LPOP l").await;
        }
        let (reply, ops) = db.run("RPOP l").await;
        assert_eq!(reply, text("f"));
        assert_eq!(ops, [delete(item(1, M + 3)), delete("l"), delete(directory_key(b"l"))]);
        assert_eq!(db.run("RPOP l").await, (Response::Null, Vec::new()));

        // DEL of a per-element list: the header, the directory record and
        // one range delete over the collection.
        let (from, to) = collection_range(2);
        let (reply, ops) = db.run("DEL long").await;
        assert_eq!(reply, Response::Integer(1));
        assert_eq!(ops, [delete(directory_key(b"long")), Op::DeleteRange(from.to_vec(), to.to_vec()), delete("long")]);
    }

    #[tokio::test]
    async fn a_refused_push_plans_no_batch() {
        let db = Fixture::new();
        let raw = &db.engine().db;
        raw.put("low", header(7, 1, 3)).unwrap();
        raw.put("high", header(8, u64::MAX - 3, u64::MAX - 1)).unwrap();
        for line in ["LPUSH low a b", "RPUSH high a b"] {
            let error = db.plan(line, 0).err().unwrap_or_else(|| panic!("{} was not refused", line));
            assert_eq!(error.to_string(), format!("Database error: {}", POSITIONS_EXHAUSTED), "{}", line);
        }
        // What fits is written whole.
        let (reply, ops) = db.run("LPUSH low a").await;
        assert_eq!(reply, Response::Integer(3));
        assert_eq!(ops, [put(item(7, 0), "a"), put("low", header(7, 0, 3))]);
        let (reply, ops) = db.run("RPUSH high a").await;
        assert_eq!(reply, Response::Integer(3));
        assert_eq!(ops, [put(item(8, u64::MAX - 1), "a"), put("high", header(8, u64::MAX - 3, u64::MAX))]);
        assert!(db.plan("LPUSH low b", 0).is_err());
        assert!(db.plan("RPUSH high b", 0).is_err());
    }

    #[tokio::test]
    async fn a_write_over_an_expired_per_element_list_removes_it_in_the_same_batch() {
        let db = Fixture::new();
        db.run("RPUSH l a b c").await;
        // Give the list an expiry time of 1000.
        let expiring = super::per_element_record(
            super::ValueType::List,
            Some(1000),
            &super::PerElementBody::List(ListBody { cid: 1, head: M, tail: M + 3 }),
        );
        db.engine().db.put("l", &expiring).unwrap();
        let (from, to) = collection_range(1);
        let teardown = [delete(directory_key(b"l")), Op::DeleteRange(from.to_vec(), to.to_vec())];

        // A pop finds nothing: the teardown and the header's delete.
        let outcome = db.plan("LPOP l", 1000).unwrap();
        assert_eq!(outcome.reply, Response::Null);
        assert_eq!(operations(outcome.batch.as_ref().unwrap()), [&teardown[..], &[delete("l")]].concat());
        // A push starts a new inline list over it.
        let (reply, ops) = db.run_at("RPUSH l x", 1000).await;
        assert_eq!(reply, Response::Integer(1));
        assert_eq!(ops, [&teardown[..], &[put("l", [0x21, 0x00, 0x01, 0x01, b'x'])]].concat());
        // A push of three starts a new per-element list, with the next ID.
        db.engine().db.put("l", &expiring).unwrap();
        let (reply, ops) = db.run_at("LPUSH l x y z", 1000).await;
        assert_eq!(reply, Response::Integer(3));
        assert_eq!(
            ops,
            [
                &teardown[..],
                &[
                    put(directory_key(b"l"), 2u64.to_be_bytes()),
                    put(item(2, M), "z"),
                    put(item(2, M + 1), "y"),
                    put(item(2, M + 2), "x"),
                    put("l", header(2, M, M + 3)),
                ]
            ]
            .concat()
        );
    }
}

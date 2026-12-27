//! Inline collection bodies: the whole collection inside the header record.
//!
//! Every body is `varint n` followed by `n` entries:
//!
//! | Type | Entry | Order |
//! |---|---|---|
//! | list | `bstr item` | head first |
//! | set | `bstr member` | strictly ascending by member bytes |
//! | hash | `bstr field, bstr value` | strictly ascending by field bytes |
//! | zset | `score8, bstr member` | strictly ascending by `(score8, member)` |
//! | stream | `bstr id, varint m, m × (bstr field, bstr value)` | insertion order; an entry's fields in the order they were written, a field may repeat |
//!
//! The decoders borrow from the body, check every length and every ordering
//! rule, and reject bytes left over after the last entry.
//!
//! The fields of a stream entry have the layout of a hash body and none of
//! its rules: [`decode_fields`] reads them, in any order and with repeats.

use super::codec::{bstr_len, decode_score, put_bstr, put_u64be, put_varint, strict_stream_id, varint_len, DecodeError, Reader};
use crate::data_types::StreamId;

/// Read the entry count and refuse one that cannot fit in the rest of the
/// body, so a corrupt count never drives an allocation. `min_entry_len` is
/// the size of the smallest possible entry.
fn entry_count(reader: &mut Reader<'_>, min_entry_len: usize) -> Result<usize, DecodeError> {
    let at = reader.position();
    let count = reader.varint()?;
    if count > (reader.remaining() / min_entry_len) as u64 {
        return Err(DecodeError::new("the entry count is larger than the record can hold", at));
    }
    Ok(count as usize)
}

/// A list body: the items, head first.
pub fn decode_list(body: &[u8]) -> Result<Vec<&[u8]>, DecodeError> {
    let mut reader = Reader::new(body);
    let count = entry_count(&mut reader, 1)?;
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        items.push(reader.bstr()?);
    }
    reader.finish()?;
    Ok(items)
}

/// Encode a list body (also the layout of a set body) onto `out`.
pub fn encode_list<'a, I>(out: &mut Vec<u8>, items: I)
where
    I: IntoIterator<Item = &'a [u8]>,
    I::IntoIter: ExactSizeIterator,
{
    let items = items.into_iter();
    put_varint(out, items.len() as u64);
    for item in items {
        put_bstr(out, item);
    }
}

/// Encoded size of a list or set body.
pub fn list_len<'a>(items: impl IntoIterator<Item = &'a [u8]>) -> usize {
    let (count, bytes) = items.into_iter().fold((0u64, 0usize), |(count, bytes), item| (count + 1, bytes + bstr_len(item.len())));
    varint_len(count) + bytes
}

/// A set body: the members, in ascending order.
pub fn decode_set(body: &[u8]) -> Result<Vec<&[u8]>, DecodeError> {
    let mut reader = Reader::new(body);
    let count = entry_count(&mut reader, 1)?;
    let mut members: Vec<&[u8]> = Vec::with_capacity(count);
    for _ in 0..count {
        let at = reader.position();
        let member = reader.bstr()?;
        if members.last().is_some_and(|previous| *previous >= member) {
            return Err(DecodeError::new("set members are not in strictly ascending order", at));
        }
        members.push(member);
    }
    reader.finish()?;
    Ok(members)
}

/// Encode a set body. `members` must be strictly ascending.
pub fn encode_set<'a, I>(out: &mut Vec<u8>, members: I)
where
    I: IntoIterator<Item = &'a [u8]>,
    I::IntoIter: ExactSizeIterator,
{
    encode_list(out, members)
}

/// A hash body: `(field, value)` pairs, in ascending field order.
pub fn decode_hash(body: &[u8]) -> Result<Vec<(&[u8], &[u8])>, DecodeError> {
    let mut reader = Reader::new(body);
    let count = entry_count(&mut reader, 2)?;
    let mut pairs: Vec<(&[u8], &[u8])> = Vec::with_capacity(count);
    for _ in 0..count {
        let at = reader.position();
        let field = reader.bstr()?;
        if pairs.last().is_some_and(|(previous, _)| *previous >= field) {
            return Err(DecodeError::new("hash fields are not in strictly ascending order", at));
        }
        pairs.push((field, reader.bstr()?));
    }
    reader.finish()?;
    Ok(pairs)
}

/// Encode a hash body. `pairs` must be strictly ascending by field.
pub fn encode_hash<'a, I>(out: &mut Vec<u8>, pairs: I)
where
    I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
    I::IntoIter: ExactSizeIterator,
{
    let pairs = pairs.into_iter();
    put_varint(out, pairs.len() as u64);
    for (field, value) in pairs {
        put_bstr(out, field);
        put_bstr(out, value);
    }
}

/// The fields of one stream entry: `varint m`, then `m` `(field, value)`
/// pairs in the order they were written. Unlike a hash body, the pairs are
/// in no particular order and a field may appear more than once: the order
/// is data. (Entries written before this was so have their fields in
/// ascending order, each once; they are read the same way.)
pub fn decode_fields(value: &[u8]) -> Result<Vec<(&[u8], &[u8])>, DecodeError> {
    let mut reader = Reader::new(value);
    let fields = read_fields(&mut reader)?;
    reader.finish()?;
    Ok(fields)
}

fn read_fields<'a>(reader: &mut Reader<'a>) -> Result<Vec<(&'a [u8], &'a [u8])>, DecodeError> {
    let count = entry_count(reader, 2)?;
    let mut fields: Vec<(&[u8], &[u8])> = Vec::with_capacity(count);
    for _ in 0..count {
        let field = reader.bstr()?;
        fields.push((field, reader.bstr()?));
    }
    Ok(fields)
}

/// Encode the fields of one stream entry, in the order given.
pub fn encode_fields<'a, I>(out: &mut Vec<u8>, fields: I)
where
    I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
    I::IntoIter: ExactSizeIterator,
{
    encode_hash(out, fields)
}

/// A sorted-set body: `(score8, member)` entries in ascending order of that
/// pair. `score8` is the sortable form of the score (see
/// [`encode_score`](super::codec::encode_score)).
///
/// Strict ordering of the pairs is checked here. That no member appears
/// twice with different scores is checked by [`zset_members_are_unique`],
/// which this function calls only in debug builds, because it needs a
/// temporary set.
pub fn decode_zset(body: &[u8]) -> Result<Vec<(u64, &[u8])>, DecodeError> {
    let mut reader = Reader::new(body);
    let count = entry_count(&mut reader, 9)?;
    let mut entries: Vec<(u64, &[u8])> = Vec::with_capacity(count);
    for _ in 0..count {
        let at = reader.position();
        let score8 = reader.u64be()?;
        if decode_score(score8).is_none() {
            return Err(DecodeError::new("a sorted-set score is not a number", at));
        }
        let entry = (score8, reader.bstr()?);
        if entries.last().is_some_and(|previous| *previous >= entry) {
            return Err(DecodeError::new("sorted-set entries are not in strictly ascending order", at));
        }
        entries.push(entry);
    }
    reader.finish()?;
    if cfg!(debug_assertions) && !zset_members_are_unique(&entries) {
        return Err(DecodeError::new("a sorted-set member appears more than once", 0));
    }
    Ok(entries)
}

/// True if no member appears in more than one entry.
pub fn zset_members_are_unique(entries: &[(u64, &[u8])]) -> bool {
    let mut seen = std::collections::HashSet::with_capacity(entries.len());
    entries.iter().all(|(_, member)| seen.insert(*member))
}

/// Encode a sorted-set body. `entries` must be strictly ascending and name
/// each member once.
pub fn encode_zset<'a, I>(out: &mut Vec<u8>, entries: I)
where
    I: IntoIterator<Item = (u64, &'a [u8])>,
    I::IntoIter: ExactSizeIterator,
{
    let entries = entries.into_iter();
    put_varint(out, entries.len() as u64);
    for (score8, member) in entries {
        put_u64be(out, score8);
        put_bstr(out, member);
    }
}

/// One entry of an inline stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamEntryRef<'a> {
    /// The ID text exactly as stored.
    pub id: &'a [u8],
    /// `(field, value)` pairs in stored order: the order they were
    /// written in. A field may appear more than once.
    pub fields: Vec<(&'a [u8], &'a [u8])>,
}

/// A stream body: the entries in stored order.
///
/// Without `freeform`, every ID must be strict-canonical and greater than
/// the one before it. With `freeform` an ID is any byte string.
pub fn decode_stream(body: &[u8], freeform: bool) -> Result<Vec<StreamEntryRef<'_>>, DecodeError> {
    let mut reader = Reader::new(body);
    let count = entry_count(&mut reader, 2)?;
    let mut entries: Vec<StreamEntryRef<'_>> = Vec::with_capacity(count);
    let mut last: Option<StreamId> = None;
    for _ in 0..count {
        let at = reader.position();
        let id = reader.bstr()?;
        if !freeform {
            let parsed = strict_stream_id(id).ok_or(DecodeError::new("a stream ID is not in canonical form", at))?;
            if last.is_some_and(|last| parsed <= last) {
                return Err(DecodeError::new("stream IDs are not in strictly ascending order", at));
            }
            last = Some(parsed);
        }
        let fields = read_fields(&mut reader)?;
        entries.push(StreamEntryRef { id, fields });
    }
    reader.finish()?;
    Ok(entries)
}

/// Append one stream entry. `fields` are stored in the order given.
pub fn put_stream_entry<'a, I>(out: &mut Vec<u8>, id: &[u8], fields: I)
where
    I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
    I::IntoIter: ExactSizeIterator,
{
    put_bstr(out, id);
    encode_fields(out, fields);
}

/// Encode a stream body.
pub fn encode_stream(out: &mut Vec<u8>, entries: &[StreamEntryRef<'_>]) {
    put_varint(out, entries.len() as u64);
    for entry in entries {
        put_stream_entry(out, entry.id, entry.fields.iter().copied());
    }
}

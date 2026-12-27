use serde::{Deserialize, Serialize, Deserializer, Serializer};
use std::collections::{HashMap, HashSet, BTreeMap};
use std::time::SystemTime;

/// Error text returned when a command is used on a key of another type.
pub const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";

/// Resolve Redis-style inclusive `start..=stop` indexes, where negative values
/// count from the end, into a half-open range that is safe to slice with.
pub(crate) fn resolve_range(start: i64, stop: i64, len: usize) -> std::ops::Range<usize> {
    let len = len as i64;
    let start = if start < 0 { (len + start).max(0) } else { start.min(len) };
    let stop = if stop < 0 { len + stop } else { stop.min(len - 1) };
    if stop < start {
        0..0
    } else {
        start as usize..(stop + 1) as usize
    }
}

/// Error text for a stream ID or range bound that is not `<ms>-<seq>`.
pub const INVALID_STREAM_ID: &str = "ERR Invalid stream ID specified as stream command argument";
/// Error text for an `XADD` ID that is not greater than the stream's last ID.
pub const STREAM_ID_TOO_SMALL: &str =
    "ERR The ID specified in XADD is equal or smaller than the target stream top item";
/// Error text for `XADD` with the ID `0-0`.
pub const STREAM_ID_ZERO: &str = "ERR The ID specified in XADD must be greater than 0-0";
/// Error text for `XADD` to a stream whose last ID is the greatest possible.
pub const STREAM_ID_EXHAUSTED: &str =
    "ERR The stream has exhausted the last possible ID, unable to add more items";
/// Error text for a sorted-set score that is not a number.
pub const NOT_A_FLOAT: &str = "ERR value is not a valid float";

/// A stream entry ID: milliseconds and a sequence number, written
/// `<ms>-<seq>`. IDs order numerically, by `ms` and then by `seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamId {
    pub ms: u64,
    pub seq: u64,
}

impl StreamId {
    /// `0-0`: below every ID a stream can hold.
    pub const MIN: StreamId = StreamId { ms: 0, seq: 0 };
    /// The greatest possible ID.
    pub const MAX: StreamId = StreamId { ms: u64::MAX, seq: u64::MAX };

    /// One half of an ID: decimal digits that fit in a `u64`. Leading zeros
    /// and one leading `+` are accepted, as Redis accepts them; anything
    /// else (an empty string, `-`, spaces, other characters) is not.
    fn parse_part(text: &str) -> Option<u64> {
        text.parse().ok()
    }

    /// Parse `<ms>-<seq>`, or `<ms>` alone, which stands for
    /// `<ms>-<missing_seq>`.
    pub fn parse(text: &str, missing_seq: u64) -> Option<StreamId> {
        match text.split_once('-') {
            Some((ms, seq)) => Some(StreamId { ms: Self::parse_part(ms)?, seq: Self::parse_part(seq)? }),
            None => Some(StreamId { ms: Self::parse_part(text)?, seq: missing_seq }),
        }
    }

    /// The ID right after this one, or `None` after [`StreamId::MAX`]. After
    /// the last sequence number of a millisecond comes the next millisecond.
    pub fn next(self) -> Option<StreamId> {
        match self.seq.checked_add(1) {
            Some(seq) => Some(StreamId { ms: self.ms, seq }),
            None => Some(StreamId { ms: self.ms.checked_add(1)?, seq: 0 }),
        }
    }
}

impl std::fmt::Display for StreamId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.ms, self.seq)
    }
}

/// The ID argument of `XADD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XAddId {
    /// `*`: the server chooses the whole ID from its clock.
    Auto,
    /// `<ms>-*`: the server chooses the sequence number within `ms`.
    AutoSeq(u64),
    /// `<ms>-<seq>`, or `<ms>` alone, which means `<ms>-0`.
    Explicit(StreamId),
}

impl XAddId {
    /// Parse the ID argument of `XADD`. Fails with [`INVALID_STREAM_ID`], or
    /// with [`STREAM_ID_ZERO`] for an explicit `0-0`.
    pub fn parse(text: &str) -> Result<XAddId, String> {
        if text == "*" {
            return Ok(XAddId::Auto);
        }
        if let Some(ms) = text.strip_suffix("-*") {
            // `ms` must be the whole millisecond part: `1-2-*` is invalid.
            return match ms.contains('-') {
                false => StreamId::parse_part(ms).map(XAddId::AutoSeq).ok_or_else(|| INVALID_STREAM_ID.to_string()),
                true => Err(INVALID_STREAM_ID.to_string()),
            };
        }
        match StreamId::parse(text, 0) {
            Some(StreamId::MIN) => Err(STREAM_ID_ZERO.to_string()),
            Some(id) => Ok(XAddId::Explicit(id)),
            None => Err(INVALID_STREAM_ID.to_string()),
        }
    }

    /// The ID a new entry gets in a stream whose last ID is `last`
    /// ([`StreamId::MIN`] for an empty stream), when the clock shows
    /// `now_ms`. The result is always greater than `last`.
    ///
    /// - `*` is `now_ms-0` when the clock is ahead of `last`, and otherwise
    ///   the ID right after `last`, so IDs never go back when the clock does.
    /// - `<ms>-*` is `<ms>-0` when `ms` is ahead of `last`, and the next
    ///   sequence number when `ms` is the millisecond of `last`.
    /// - An explicit ID must be greater than `last`.
    ///
    /// Fails with [`STREAM_ID_EXHAUSTED`] when `last` is [`StreamId::MAX`],
    /// and with [`STREAM_ID_TOO_SMALL`] when the request cannot be met with
    /// an ID greater than `last`.
    pub fn resolve(self, last: StreamId, now_ms: u64) -> Result<StreamId, String> {
        if last == StreamId::MAX {
            return Err(STREAM_ID_EXHAUSTED.to_string());
        }
        let id = match self {
            XAddId::Auto if now_ms > last.ms => StreamId { ms: now_ms, seq: 0 },
            // `last` is not the maximum, so there is a next ID.
            XAddId::Auto => last.next().ok_or_else(|| STREAM_ID_EXHAUSTED.to_string())?,
            XAddId::AutoSeq(ms) if ms == last.ms => match last.seq.checked_add(1) {
                Some(seq) => StreamId { ms, seq },
                None => return Err(STREAM_ID_TOO_SMALL.to_string()),
            },
            XAddId::AutoSeq(ms) => StreamId { ms, seq: 0 },
            XAddId::Explicit(id) => id,
        };
        if id > last {
            Ok(id)
        } else {
            Err(STREAM_ID_TOO_SMALL.to_string())
        }
    }
}

/// Parse the two bounds of `XRANGE`. `-` is the lowest ID and `+` the
/// greatest. `<ms>` alone is `<ms>-0` as a start and `<ms>-<max>` as an end.
/// Fails with [`INVALID_STREAM_ID`].
pub fn parse_stream_range(start: &str, end: &str) -> Result<(StreamId, StreamId), String> {
    let bound = |text: &str, missing_seq: u64| match text {
        "-" => Some(StreamId::MIN),
        "+" => Some(StreamId::MAX),
        other => StreamId::parse(other, missing_seq),
    };
    match (bound(start, 0), bound(end, u64::MAX)) {
        (Some(lower), Some(upper)) => Ok((lower, upper)),
        _ => Err(INVALID_STREAM_ID.to_string()),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DataType {
    String(String),
    List(Vec<String>),
    Set(HashSet<String>),
    Hash(HashMap<String, String>),
    SortedSet(BTreeMap<String, f64>), // member -> score
    Json(serde_json::Value),
    Stream(Vec<StreamEntry>),
}

// Custom serialization to handle JSON values
impl Serialize for DataType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        enum DataTypeRepr {
            String(String),
            List(Vec<String>),
            Set(HashSet<String>),
            Hash(HashMap<String, String>),
            SortedSet(BTreeMap<String, f64>),
            Json(String), // Store JSON as string
            Stream(Vec<StreamEntry>),
        }
        
        let repr = match self {
            DataType::String(s) => DataTypeRepr::String(s.clone()),
            DataType::List(l) => DataTypeRepr::List(l.clone()),
            DataType::Set(s) => DataTypeRepr::Set(s.clone()),
            DataType::Hash(h) => DataTypeRepr::Hash(h.clone()),
            DataType::SortedSet(z) => DataTypeRepr::SortedSet(z.clone()),
            DataType::Json(j) => DataTypeRepr::Json(j.to_string()),
            DataType::Stream(s) => DataTypeRepr::Stream(s.clone()),
        };
        
        repr.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DataType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        enum DataTypeRepr {
            String(String),
            List(Vec<String>),
            Set(HashSet<String>),
            Hash(HashMap<String, String>),
            SortedSet(BTreeMap<String, f64>),
            Json(String), // JSON stored as string
            Stream(Vec<StreamEntry>),
        }
        
        let repr = DataTypeRepr::deserialize(deserializer)?;
        
        Ok(match repr {
            DataTypeRepr::String(s) => DataType::String(s),
            DataTypeRepr::List(l) => DataType::List(l),
            DataTypeRepr::Set(s) => DataType::Set(s),
            DataTypeRepr::Hash(h) => DataType::Hash(h),
            DataTypeRepr::SortedSet(z) => DataType::SortedSet(z),
            DataTypeRepr::Json(j) => {
                let value = serde_json::from_str(&j)
                    .map_err(serde::de::Error::custom)?;
                DataType::Json(value)
            },
            DataTypeRepr::Stream(s) => DataType::Stream(s),
        })
    }
}

/// One entry of a stream.
///
/// The order and the names of these fields are the format-1 layout of an
/// entry on disk (bincode writes them one after another): do not reorder
/// them or add serde attributes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamEntry {
    pub id: String,
    pub timestamp: SystemTime,
    /// The entry's field-value pairs, exactly as `XADD` was given them: in
    /// that order, and with a field that was named twice in it twice.
    ///
    /// This was a `HashMap` once. Bincode writes a map and a list of pairs
    /// the same way (the count as 8 bytes, then each key and value), so
    /// entries stored then are read as they are, with their pairs in the
    /// order the map happened to be written in.
    pub fields: Vec<(String, String)>,
}

impl DataType {
    pub fn type_name(&self) -> &'static str {
        match self {
            DataType::String(_) => "string",
            DataType::List(_) => "list",
            DataType::Set(_) => "set",
            DataType::Hash(_) => "hash",
            DataType::SortedSet(_) => "zset",
            DataType::Json(_) => "json",
            DataType::Stream(_) => "stream",
        }
    }
}

// String operations
impl DataType {
    pub fn as_string(&self) -> Option<&String> {
        match self {
            DataType::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_string_mut(&mut self) -> Option<&mut String> {
        match self {
            DataType::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn incr(&mut self, delta: i64) -> Result<i64, String> {
        match self {
            DataType::String(s) => {
                // The Redis rule: `+12`, `012` and `-0` are text, not integers.
                let val: i64 = crate::protocol::parse_integer(s).ok_or("Value is not an integer")?;
                let new_val = val
                    .checked_add(delta)
                    .ok_or("Increment or decrement would overflow")?;
                *s = new_val.to_string();
                Ok(new_val)
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }
}

// List operations
impl DataType {
    pub fn as_list(&self) -> Option<&Vec<String>> {
        match self {
            DataType::List(l) => Some(l),
            _ => None,
        }
    }

    pub fn as_list_mut(&mut self) -> Option<&mut Vec<String>> {
        match self {
            DataType::List(l) => Some(l),
            _ => None,
        }
    }

    pub fn lpush(&mut self, values: Vec<String>) -> Result<usize, String> {
        match self {
            DataType::List(l) => {
                // Push values in the order they appear
                for v in values.into_iter() {
                    l.insert(0, v);
                }
                Ok(l.len())
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn rpush(&mut self, values: Vec<String>) -> Result<usize, String> {
        match self {
            DataType::List(l) => {
                l.extend(values);
                Ok(l.len())
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn lpop(&mut self) -> Result<Option<String>, String> {
        match self {
            DataType::List(l) => Ok(if l.is_empty() { None } else { Some(l.remove(0)) }),
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn rpop(&mut self) -> Result<Option<String>, String> {
        match self {
            DataType::List(l) => Ok(l.pop()),
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn lrange(&self, start: i64, stop: i64) -> Result<Vec<String>, String> {
        match self {
            DataType::List(l) => {
                Ok(l[resolve_range(start, stop, l.len())].to_vec())
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }
}

// Set operations
impl DataType {
    pub fn as_set(&self) -> Option<&HashSet<String>> {
        match self {
            DataType::Set(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_set_mut(&mut self) -> Option<&mut HashSet<String>> {
        match self {
            DataType::Set(s) => Some(s),
            _ => None,
        }
    }

    pub fn sadd(&mut self, members: Vec<String>) -> Result<usize, String> {
        match self {
            DataType::Set(s) => {
                let mut added = 0;
                for member in members {
                    if s.insert(member) {
                        added += 1;
                    }
                }
                Ok(added)
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn srem(&mut self, members: Vec<String>) -> Result<usize, String> {
        match self {
            DataType::Set(s) => {
                let mut removed = 0;
                for member in members {
                    if s.remove(&member) {
                        removed += 1;
                    }
                }
                Ok(removed)
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn sismember(&self, member: &str) -> Result<bool, String> {
        match self {
            DataType::Set(s) => Ok(s.contains(member)),
            _ => Err(WRONGTYPE.to_string()),
        }
    }
}

// Hash operations
impl DataType {
    pub fn as_hash(&self) -> Option<&HashMap<String, String>> {
        match self {
            DataType::Hash(h) => Some(h),
            _ => None,
        }
    }

    pub fn as_hash_mut(&mut self) -> Option<&mut HashMap<String, String>> {
        match self {
            DataType::Hash(h) => Some(h),
            _ => None,
        }
    }

    pub fn hset(&mut self, field: String, value: String) -> Result<bool, String> {
        match self {
            DataType::Hash(h) => {
                let is_new = !h.contains_key(&field);
                h.insert(field, value);
                Ok(is_new)
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn hget(&self, field: &str) -> Result<Option<String>, String> {
        match self {
            DataType::Hash(h) => Ok(h.get(field).cloned()),
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn hdel(&mut self, fields: Vec<String>) -> Result<usize, String> {
        match self {
            DataType::Hash(h) => {
                let mut deleted = 0;
                for field in fields {
                    if h.remove(&field).is_some() {
                        deleted += 1;
                    }
                }
                Ok(deleted)
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }
}

// Sorted Set operations
impl DataType {
    pub fn as_sorted_set(&self) -> Option<&BTreeMap<String, f64>> {
        match self {
            DataType::SortedSet(z) => Some(z),
            _ => None,
        }
    }

    pub fn as_sorted_set_mut(&mut self) -> Option<&mut BTreeMap<String, f64>> {
        match self {
            DataType::SortedSet(z) => Some(z),
            _ => None,
        }
    }

    pub fn zadd(&mut self, members: Vec<(f64, String)>) -> Result<usize, String> {
        match self {
            DataType::SortedSet(z) => {
                let mut added = 0;
                for (score, member) in members {
                    if !z.contains_key(&member) {
                        added += 1;
                    }
                    z.insert(member, score);
                }
                Ok(added)
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn zrem(&mut self, members: Vec<String>) -> Result<usize, String> {
        match self {
            DataType::SortedSet(z) => {
                let mut removed = 0;
                for member in members {
                    if z.remove(&member).is_some() {
                        removed += 1;
                    }
                }
                Ok(removed)
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn zscore(&self, member: &str) -> Result<Option<f64>, String> {
        match self {
            DataType::SortedSet(z) => Ok(z.get(member).copied()),
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn zrange(&self, start: i64, stop: i64, with_scores: bool) -> Result<Vec<(String, Option<f64>)>, String> {
        match self {
            DataType::SortedSet(z) => {
                // Order by score, then by member so equal scores are stable.
                let mut sorted: Vec<(&String, &f64)> = z.iter().collect();
                sorted.sort_by(|a, b| a.1.total_cmp(b.1).then_with(|| a.0.cmp(b.0)));

                Ok(sorted[resolve_range(start, stop, sorted.len())]
                    .iter()
                    .map(|(member, score)| {
                        ((*member).clone(), if with_scores { Some(**score) } else { None })
                    })
                    .collect())
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }
}

// JSON operations
impl DataType {
    pub fn as_json(&self) -> Option<&serde_json::Value> {
        match self {
            DataType::Json(j) => Some(j),
            _ => None,
        }
    }

    pub fn as_json_mut(&mut self) -> Option<&mut serde_json::Value> {
        match self {
            DataType::Json(j) => Some(j),
            _ => None,
        }
    }

    pub fn json_set(&mut self, path: &str, value: serde_json::Value) -> Result<(), String> {
        match self {
            DataType::Json(j) => {
                if path == "$" || path == "." {
                    *j = value;
                    Ok(())
                } else {
                    // Simple path implementation - in production, use jsonpath library
                    Err("Complex JSON paths not yet implemented".to_string())
                }
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn json_get(&self, path: &str) -> Result<Option<serde_json::Value>, String> {
        match self {
            DataType::Json(j) => {
                if path == "$" || path == "." {
                    Ok(Some(j.clone()))
                } else {
                    // Simple path implementation - in production, use jsonpath library
                    Err("Complex JSON paths not yet implemented".to_string())
                }
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }
}

// Stream operations
impl DataType {
    pub fn as_stream(&self) -> Option<&Vec<StreamEntry>> {
        match self {
            DataType::Stream(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_stream_mut(&mut self) -> Option<&mut Vec<StreamEntry>> {
        match self {
            DataType::Stream(s) => Some(s),
            _ => None,
        }
    }

    /// `XADD` with the system time. `id` is the ID argument as text; `None`
    /// means `*`.
    pub fn xadd(&mut self, id: Option<String>, fields: Vec<(String, String)>) -> Result<String, String> {
        let now_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.xadd_at(id, fields, now_ms)
    }

    /// [`DataType::xadd`] with the current time, in milliseconds since the
    /// Unix epoch, supplied by the caller. Only `*` depends on it.
    pub fn xadd_at(&mut self, id: Option<String>, fields: Vec<(String, String)>, now_ms: u64) -> Result<String, String> {
        let id = match id {
            Some(id) => XAddId::parse(&id)?,
            None => XAddId::Auto,
        };
        self.xadd_parsed(id, fields, now_ms)
    }

    /// Append an entry whose ID argument is already parsed. Returns the ID
    /// the entry got, in canonical `<ms>-<seq>` form. See
    /// [`XAddId::resolve`] for the rules.
    pub fn xadd_parsed(&mut self, id: XAddId, fields: Vec<(String, String)>, now_ms: u64) -> Result<String, String> {
        let last = self.stream_last_id()?;
        match self {
            DataType::Stream(s) => {
                let id = id.resolve(last, now_ms)?.to_string();
                s.push(StreamEntry { id: id.clone(), timestamp: SystemTime::now(), fields });
                Ok(id)
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    /// The stream's last ID: the greatest ID of its entries, or
    /// [`StreamId::MIN`] for an empty stream.
    ///
    /// Every ID `XADD` stores is greater than the one before, so this is the
    /// ID of the final entry. A stream written before IDs were checked may
    /// hold IDs in any order and IDs that are not `<ms>-<seq>` at all. For
    /// that reason every entry is looked at, and entries whose ID does not
    /// parse are skipped: the last ID of a stream holding only such entries
    /// is `0-0`.
    pub fn stream_last_id(&self) -> Result<StreamId, String> {
        match self {
            DataType::Stream(s) => {
                Ok(s.iter().filter_map(|entry| StreamId::parse(&entry.id, 0)).max().unwrap_or(StreamId::MIN))
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    /// The entries with an ID from `start` to `end`, both inclusive, in
    /// ascending numeric ID order, at most `count` of them. See
    /// [`parse_stream_range`] for the bounds.
    ///
    /// Streams written before IDs were checked may hold entries that this
    /// rule does not order:
    ///
    /// - An entry whose stored ID does not parse as `<ms>-<seq>` or `<ms>`
    ///   is returned only when the bounds are exactly `-` and `+`. Such
    ///   entries come before every entry with a valid ID, in the order they
    ///   were added.
    /// - An entry whose stored ID parses sorts by its numeric value and is
    ///   returned with the text it was stored with (`5` or `007-1`, say).
    ///   Entries with equal IDs stay in the order they were added.
    pub fn xrange(&self, start: &str, end: &str, count: Option<usize>) -> Result<Vec<StreamEntry>, String> {
        match self {
            DataType::Stream(s) => {
                let (lower, upper) = parse_stream_range(start, end)?;
                let whole_stream = start == "-" && end == "+";

                // `None` sorts before every `Some`, and the sort is stable.
                let mut entries: Vec<(Option<StreamId>, &StreamEntry)> =
                    s.iter().map(|entry| (StreamId::parse(&entry.id, 0), entry)).collect();
                entries.sort_by_key(|(id, _)| *id);

                Ok(entries
                    .into_iter()
                    .filter(|(id, _)| match id {
                        Some(id) => *id >= lower && *id <= upper,
                        None => whole_stream,
                    })
                    .take(count.unwrap_or(usize::MAX))
                    .map(|(_, entry)| entry.clone())
                    .collect())
            }
            _ => Err(WRONGTYPE.to_string()),
        }
    }

    pub fn xlen(&self) -> Result<usize, String> {
        match self {
            DataType::Stream(s) => Ok(s.len()),
            _ => Err(WRONGTYPE.to_string()),
        }
    }
}
#[cfg(test)]
mod stream_id_tests {
    use super::*;

    fn id(ms: u64, seq: u64) -> StreamId {
        StreamId { ms, seq }
    }

    #[test]
    fn ids_parse_as_two_unsigned_64_bit_numbers() {
        assert_eq!(StreamId::parse("5-3", 0), Some(id(5, 3)));
        assert_eq!(StreamId::parse("5", 0), Some(id(5, 0)));
        assert_eq!(StreamId::parse("5", u64::MAX), Some(id(5, u64::MAX)));
        assert_eq!(StreamId::parse("5-3", u64::MAX), Some(id(5, 3)));
        assert_eq!(StreamId::parse("18446744073709551615-18446744073709551615", 0), Some(StreamId::MAX));
        assert_eq!(StreamId::parse("0-0", 9), Some(StreamId::MIN));
        // Not canonical, but read the way Redis reads them.
        assert_eq!(StreamId::parse("007-01", 0), Some(id(7, 1)));
        assert_eq!(StreamId::parse("+5-+1", 0), Some(id(5, 1)));
        assert_eq!(StreamId::parse("+05", 0), Some(id(5, 0)));
        for invalid in [
            "", "-", "+", "*", "5-", "-5", "5--1", "5--0", "5-+", "++5-1", "+-5", "5-1-2", " 5-1", "5-1 ", "5- 1", "5.0-1",
            "0x5-1", "5-*", "abc", "5_0", "18446744073709551616-0", "0-18446744073709551616", "٥-١",
        ] {
            assert_eq!(StreamId::parse(invalid, 0), None, "{:?}", invalid);
        }
    }

    #[test]
    fn ids_order_numerically_and_print_canonically() {
        assert!(id(9, 0) < id(10, 0));
        assert!(id(9, 99) < id(10, 0));
        assert!(id(10, 2) < id(10, 10));
        assert_eq!(id(7, 1).to_string(), "7-1");
        assert_eq!(StreamId::MAX.to_string(), "18446744073709551615-18446744073709551615");
        assert_eq!(id(5, 0).next(), Some(id(5, 1)));
        assert_eq!(id(5, u64::MAX).next(), Some(id(6, 0)));
        assert_eq!(id(u64::MAX, u64::MAX - 1).next(), Some(StreamId::MAX));
        assert_eq!(StreamId::MAX.next(), None);
    }

    #[test]
    fn the_xadd_argument_is_parsed() {
        assert_eq!(XAddId::parse("*"), Ok(XAddId::Auto));
        assert_eq!(XAddId::parse("5-*"), Ok(XAddId::AutoSeq(5)));
        assert_eq!(XAddId::parse("005-*"), Ok(XAddId::AutoSeq(5)));
        assert_eq!(XAddId::parse("0-*"), Ok(XAddId::AutoSeq(0)));
        assert_eq!(XAddId::parse("5"), Ok(XAddId::Explicit(id(5, 0))));
        assert_eq!(XAddId::parse("5-7"), Ok(XAddId::Explicit(id(5, 7))));
        assert_eq!(XAddId::parse("0-1"), Ok(XAddId::Explicit(id(0, 1))));
        for zero in ["0-0", "0", "00-000", "+0-0"] {
            assert_eq!(XAddId::parse(zero), Err(STREAM_ID_ZERO.to_string()), "{}", zero);
        }
        for invalid in ["", "**", "*-*", "*-5", "-*", "5-**", "1-2-*", "5-* ", "abc", "18446744073709551616-*"] {
            assert_eq!(XAddId::parse(invalid), Err(INVALID_STREAM_ID.to_string()), "{:?}", invalid);
        }
    }

    #[test]
    fn a_new_id_is_always_above_the_last_one() {
        let too_small = Err(STREAM_ID_TOO_SMALL.to_string());
        let exhausted = Err(STREAM_ID_EXHAUSTED.to_string());

        // `*`
        assert_eq!(XAddId::Auto.resolve(StreamId::MIN, 100), Ok(id(100, 0)));
        assert_eq!(XAddId::Auto.resolve(StreamId::MIN, 0), Ok(id(0, 1)));
        assert_eq!(XAddId::Auto.resolve(id(100, 4), 100), Ok(id(100, 5)));
        assert_eq!(XAddId::Auto.resolve(id(100, 4), 99), Ok(id(100, 5)));
        assert_eq!(XAddId::Auto.resolve(id(100, 4), 101), Ok(id(101, 0)));
        assert_eq!(XAddId::Auto.resolve(id(100, u64::MAX), 100), Ok(id(101, 0)));
        assert_eq!(XAddId::Auto.resolve(id(100, u64::MAX), 7), Ok(id(101, 0)));
        assert_eq!(XAddId::Auto.resolve(id(u64::MAX, 0), u64::MAX), Ok(id(u64::MAX, 1)));
        assert_eq!(XAddId::Auto.resolve(id(u64::MAX, u64::MAX - 1), 7), Ok(StreamId::MAX));
        assert_eq!(XAddId::Auto.resolve(StreamId::MAX, 7), exhausted);
        assert_eq!(XAddId::Auto.resolve(StreamId::MAX, u64::MAX), exhausted);

        // `<ms>-*`
        assert_eq!(XAddId::AutoSeq(0).resolve(StreamId::MIN, 100), Ok(id(0, 1)));
        assert_eq!(XAddId::AutoSeq(5).resolve(StreamId::MIN, 100), Ok(id(5, 0)));
        assert_eq!(XAddId::AutoSeq(5).resolve(id(5, 8), 100), Ok(id(5, 9)));
        assert_eq!(XAddId::AutoSeq(6).resolve(id(5, 8), 100), Ok(id(6, 0)));
        assert_eq!(XAddId::AutoSeq(4).resolve(id(5, 8), 100), too_small);
        assert_eq!(XAddId::AutoSeq(5).resolve(id(5, u64::MAX), 100), too_small);
        assert_eq!(XAddId::AutoSeq(u64::MAX).resolve(id(u64::MAX, u64::MAX - 1), 0), Ok(StreamId::MAX));
        assert_eq!(XAddId::AutoSeq(u64::MAX).resolve(StreamId::MAX, 0), exhausted);

        // Explicit
        assert_eq!(XAddId::Explicit(id(5, 9)).resolve(id(5, 8), 100), Ok(id(5, 9)));
        assert_eq!(XAddId::Explicit(id(5, 8)).resolve(id(5, 8), 100), too_small);
        assert_eq!(XAddId::Explicit(id(4, 99)).resolve(id(5, 8), 100), too_small);
        assert_eq!(XAddId::Explicit(StreamId::MAX).resolve(id(5, 8), 100), Ok(StreamId::MAX));
        assert_eq!(XAddId::Explicit(id(9, 9)).resolve(StreamId::MAX, 100), exhausted);
    }

    #[test]
    fn range_bounds_are_parsed() {
        assert_eq!(parse_stream_range("-", "+"), Ok((StreamId::MIN, StreamId::MAX)));
        assert_eq!(parse_stream_range("+", "-"), Ok((StreamId::MAX, StreamId::MIN)));
        assert_eq!(parse_stream_range("5", "5"), Ok((id(5, 0), id(5, u64::MAX))));
        assert_eq!(parse_stream_range("5-2", "7-3"), Ok((id(5, 2), id(7, 3))));
        assert_eq!(parse_stream_range("0", "007"), Ok((StreamId::MIN, id(7, u64::MAX))));
        for (start, end) in [("", "+"), ("-", ""), ("abc", "+"), ("-", "5-*"), ("*", "+"), ("(5", "+"), ("-", "18446744073709551616")] {
            assert_eq!(parse_stream_range(start, end), Err(INVALID_STREAM_ID.to_string()), "{:?} {:?}", start, end);
        }
    }

    fn stream(ids: &[&str]) -> DataType {
        DataType::Stream(
            ids.iter()
                .enumerate()
                .map(|(n, id)| StreamEntry {
                    id: id.to_string(),
                    timestamp: SystemTime::UNIX_EPOCH,
                    fields: vec![("n".to_string(), n.to_string())],
                })
                .collect(),
        )
    }

    fn ids(entries: Vec<StreamEntry>) -> Vec<String> {
        entries.into_iter().map(|entry| entry.id).collect()
    }

    #[test]
    fn xadd_stores_canonical_ids_and_refuses_the_rest() {
        let mut data = DataType::Stream(Vec::new());
        let mut add = |id: Option<&str>, now_ms: u64| data.xadd_at(id.map(str::to_string), Vec::new(), now_ms);
        assert_eq!(add(None, 50), Ok("50-0".to_string()));
        assert_eq!(add(None, 50), Ok("50-1".to_string()));
        assert_eq!(add(Some("*"), 40), Ok("50-2".to_string()));
        assert_eq!(add(Some("050-*"), 0), Ok("50-3".to_string()));
        assert_eq!(add(Some("+51"), 0), Ok("51-0".to_string()));
        assert_eq!(add(Some("51-0"), 0), Err(STREAM_ID_TOO_SMALL.to_string()));
        assert_eq!(add(Some("nope"), 0), Err(INVALID_STREAM_ID.to_string()));
        assert_eq!(add(Some("0-0"), 0), Err(STREAM_ID_ZERO.to_string()));
        assert_eq!(data.xlen(), Ok(5));
        assert_eq!(data.stream_last_id(), Ok(id(51, 0)));
        assert_eq!(ids(data.xrange("-", "+", None).unwrap()), ["50-0", "50-1", "50-2", "50-3", "51-0"]);
        assert_eq!(ids(data.xrange("50-2", "50", None).unwrap()), ["50-2", "50-3"]);
        assert_eq!(ids(data.xrange("-", "+", Some(2)).unwrap()), ["50-0", "50-1"]);
        assert_eq!(ids(data.xrange("-", "+", Some(0)).unwrap()), Vec::<String>::new());
        assert_eq!(data.xrange("x", "+", None), Err(INVALID_STREAM_ID.to_string()));

        let mut text = DataType::String("x".to_string());
        assert_eq!(text.xadd_at(None, Vec::new(), 0), Err(WRONGTYPE.to_string()));
        assert_eq!(text.stream_last_id(), Err(WRONGTYPE.to_string()));
    }

    #[test]
    fn streams_with_ids_stored_before_the_rule_are_ordered_by_a_fixed_rule() {
        // In stored order. `5` and `007-1` parse; `abc`, `` and an ID beyond
        // 64 bits do not.
        let mut data = stream(&["abc", "9-0", "5", "", "007-1", "5-0", "340282366920938463463374607431768211455-0", "7-0"]);
        assert_eq!(data.xlen(), Ok(8));
        assert_eq!(
            ids(data.xrange("-", "+", None).unwrap()),
            ["abc", "", "340282366920938463463374607431768211455-0", "5", "5-0", "7-0", "007-1", "9-0"]
        );
        assert_eq!(ids(data.xrange("-", "+", Some(4)).unwrap()), ["abc", "", "340282366920938463463374607431768211455-0", "5"]);
        // Only `- +` returns the entries without a valid ID.
        assert_eq!(ids(data.xrange("0", "+", None).unwrap()), ["5", "5-0", "7-0", "007-1", "9-0"]);
        assert_eq!(ids(data.xrange("-", "18446744073709551615", None).unwrap()), ["5", "5-0", "7-0", "007-1", "9-0"]);
        assert_eq!(ids(data.xrange("5", "7-0", None).unwrap()), ["5", "5-0", "7-0"]);
        // The last ID is the greatest valid one, wherever it is stored.
        assert_eq!(data.stream_last_id(), Ok(id(9, 0)));
        assert_eq!(data.xadd_at(Some("9-0".to_string()), Vec::new(), 0), Err(STREAM_ID_TOO_SMALL.to_string()));
        assert_eq!(data.xadd_at(None, Vec::new(), 3), Ok("9-1".to_string()));

        let mut free_form = stream(&["x", "y"]);
        assert_eq!(free_form.stream_last_id(), Ok(StreamId::MIN));
        assert_eq!(free_form.xadd_at(None, Vec::new(), 0), Ok("0-1".to_string()));
        assert_eq!(ids(free_form.xrange("-", "+", None).unwrap()), ["x", "y", "0-1"]);
    }
}

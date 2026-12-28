//! The rules of `SCAN` and `KEYS`, the commands that list the keys of the
//! database, shared by both protocols and both storage formats.
//!
//! # The walk
//!
//! Keys are visited in ascending byte order, which is the order the
//! database stores them in. A call of `SCAN` looks at the next `COUNT`
//! keys after the place its cursor names and returns those among them that
//! pass its filters (`MATCH`, `TYPE`); it replies with the cursor of the
//! place it stopped at, or with `0` when no key lies after it. `COUNT` is
//! therefore a bound on the work of one call, not a number of keys to
//! return: a call may return fewer keys, also none, and still not be the
//! last. The walk itself is in [`crate::storage::keywalk`].
//!
//! Each call reads the database as of one moment (one RocksDB iterator)
//! and takes no lock of the executor: it neither waits for a transaction
//! nor keeps one waiting, and it sees a transaction whole or not at all.
//!
//! What a full walk (calls from cursor `0` until the reply's cursor is
//! `0`) guarantees:
//!
//! - a key that exists from the first call to the last, and passes the
//!   filters, is returned (exactly once);
//! - a key that is created, deleted or expires during the walk is returned
//!   once or not at all;
//! - no key is returned twice, and the walk ends: every call continues
//!   strictly after the last key the one before looked at.
//!
//! A key whose value has expired is never returned, whether or not the
//! sweeper has removed it. Records in the reserved namespace (keys that
//! begin with a NUL byte: the elements of large collections and the
//! database's own records) are never returned.
//!
//! # The cursor
//!
//! A cursor is an unsigned decimal integer of at most 63 bits, so that it
//! fits whatever integer a client keeps it in. `0` starts a walk and, as a
//! reply, ends one. The place a walk has got to is a key, which is not a
//! number of that size, so the server remembers it: a [`CursorTable`] maps
//! each cursor it has issued to the key the walk continues after.
//!
//! - A cursor means something only to the process that issued it. After a
//!   restart, and on any other server (a replica, once there are replicas),
//!   it is unknown. The numbers are drawn from a sequence that starts at a
//!   random place in each process, so a cursor of an earlier process is
//!   not mistaken for one of this process.
//! - The table is bounded ([`CursorTable::set_capacity`], the setting
//!   `DISKDB_SCAN_CURSORS`). When it is full the cursor that has gone
//!   unused longest is forgotten. A walk in progress holds at most two
//!   entries: its current cursor and the one before, which is kept so that
//!   a call whose reply was lost can be sent again.
//! - A walk that reaches the end frees its entries. A walk that is
//!   abandoned keeps them until they are the least recently used.
//! - A cursor that is not in the table is an error ([`UNKNOWN_CURSOR`]),
//!   never a silent restart of the walk and never a jump ahead. The client
//!   starts again from `0`.

use crate::protocol::Response;
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// `COUNT` when `SCAN` does not give one.
pub const DEFAULT_COUNT: usize = 10;
/// The most keys one call of `SCAN` looks at. A larger `COUNT` is accepted
/// and means this.
pub const MAX_COUNT: usize = 10_000;
/// The default of `DISKDB_SCAN_CURSORS`: how many cursors the server
/// remembers.
pub const DEFAULT_CURSOR_CAPACITY: usize = 10_000;
/// The default of `DISKDB_KEYS_LIMIT`: the most keys `KEYS` returns.
pub const DEFAULT_KEYS_LIMIT: usize = 1_000_000;
/// The most bytes of key names one reply of `KEYS` holds, whatever
/// `DISKDB_KEYS_LIMIT` is.
pub const KEYS_MAX_REPLY_BYTES: usize = 256 * 1024 * 1024;
/// The most bytes of keys the cursor table holds on to, whatever its
/// capacity: with keys of ordinary length the capacity is reached first.
pub const MAX_CURSOR_TABLE_BYTES: usize = 64 * 1024 * 1024;

/// The error for a cursor that is not a number.
pub const INVALID_CURSOR: &str = "ERR invalid cursor";
/// The error for a cursor that is a number and that the server does not
/// know.
pub const UNKNOWN_CURSOR: &str = "ERR invalid cursor: the server does not know this cursor (it was issued before a \
                                  restart or by another server, its walk has finished, or it went unused for so long \
                                  that it was forgotten); start again from cursor 0";

/// The type of a key's value, as `TYPE` names it and `SCAN ... TYPE` asks
/// for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyType {
    String,
    List,
    Set,
    Hash,
    ZSet,
    Json,
    Stream,
}

impl KeyType {
    /// Every type, in the order of storage format 1's type tags.
    pub const ALL: [KeyType; 7] =
        [KeyType::String, KeyType::List, KeyType::Set, KeyType::Hash, KeyType::ZSet, KeyType::Json, KeyType::Stream];

    /// The name `TYPE` replies with.
    pub fn name(self) -> &'static str {
        match self {
            KeyType::String => "string",
            KeyType::List => "list",
            KeyType::Set => "set",
            KeyType::Hash => "hash",
            KeyType::ZSet => "zset",
            KeyType::Json => "json",
            KeyType::Stream => "stream",
        }
    }

    /// The type with this name, in any case. `ReJSON-RL`, the name Redis's
    /// JSON module gives its type, is accepted for `json`.
    pub fn from_name(name: &str) -> Option<KeyType> {
        if name.eq_ignore_ascii_case("ReJSON-RL") {
            return Some(KeyType::Json);
        }
        KeyType::ALL.into_iter().find(|key_type| name.eq_ignore_ascii_case(key_type.name()))
    }
}

/// The error for a `TYPE` that names no type.
pub fn unknown_type(name: &str) -> String {
    let shown: String = name.chars().take(32).collect();
    format!("ERR unknown type name '{}': SCAN TYPE takes string, list, set, zset, hash, stream or json", shown)
}

/// The number a cursor argument is, or `None` if it is not a cursor: not
/// decimal digits only, or too large for 64 bits.
pub fn parse_cursor(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// One step of a walk over the keys: what
/// [`Storage::key_page`](crate::storage::Storage::key_page) is asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyWalk {
    /// Begin strictly after this key; at the first key for `None`.
    pub after: Option<Vec<u8>>,
    /// Return only keys that match this glob pattern ([`crate::glob`]).
    pub pattern: Option<Vec<u8>>,
    /// Return only keys whose value has this type.
    pub key_type: Option<KeyType>,
    /// The most keys to look at.
    pub budget: usize,
    /// The most keys to return, and the most bytes their names may hold.
    /// A walk that finds more stops and says so ([`KeyPage::over_limit`]).
    pub limit: usize,
    pub limit_bytes: usize,
    /// The time, in milliseconds since 1970, at which a key counts as
    /// expired.
    pub now_ms: u64,
}

impl KeyWalk {
    /// One call of `SCAN`: look at `count` keys after `after`.
    pub fn scan(after: Option<Vec<u8>>, pattern: Option<&str>, key_type: Option<KeyType>, count: usize, now_ms: u64) -> KeyWalk {
        KeyWalk {
            after,
            pattern: pattern.map(|pattern| pattern.as_bytes().to_vec()),
            key_type,
            budget: count.clamp(1, MAX_COUNT),
            limit: usize::MAX,
            limit_bytes: usize::MAX,
            now_ms,
        }
    }

    /// `KEYS`: every key that matches `pattern`, up to `limit` of them.
    pub fn keys(pattern: &str, limit: usize, now_ms: u64) -> KeyWalk {
        KeyWalk {
            after: None,
            pattern: Some(pattern.as_bytes().to_vec()),
            key_type: None,
            budget: usize::MAX,
            limit,
            limit_bytes: KEYS_MAX_REPLY_BYTES,
            now_ms,
        }
    }
}

/// What one step of a walk over the keys found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyPage {
    /// The keys that passed the filters, in ascending order.
    pub keys: Vec<String>,
    /// How many keys the step looked at: read the record of, whether or
    /// not it was returned.
    pub examined: u64,
    /// Where the next step begins: after this key. `None` when no key is
    /// left for the walk.
    pub next: Option<Vec<u8>>,
    /// True if the step stopped because it had found more keys than it may
    /// return.
    pub over_limit: bool,
}

/// The reply of `SCAN`: the cursor as a bulk string, then the keys in an
/// array of their own.
pub fn reply(cursor: u64, keys: Vec<String>) -> Response {
    Response::Array(vec![
        Response::String(Some(cursor.to_string())),
        Response::Array(keys.into_iter().map(|key| Response::String(Some(key))).collect()),
    ])
}

struct Entry {
    /// The key the walk continues after.
    resume: Vec<u8>,
    /// The cursor this one was issued in reply to, while it is still kept.
    previous: Option<u64>,
    /// When the entry was last used, on the table's own clock.
    used: u64,
}

#[derive(Default)]
struct Entries {
    by_cursor: HashMap<u64, Entry>,
    /// The cursors in the order they were last used: the first is the one
    /// to forget.
    by_use: BTreeMap<u64, u64>,
    /// Counts uses. Never repeats, so it orders them.
    clock: u64,
    /// Counts cursors issued.
    issued: u64,
    /// The bytes of every `resume`.
    bytes: usize,
    forgotten: u64,
}

impl Entries {
    fn remove(&mut self, cursor: u64) -> Option<Entry> {
        let entry = self.by_cursor.remove(&cursor)?;
        self.by_use.remove(&entry.used);
        self.bytes -= entry.resume.len();
        Some(entry)
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
}

/// The cursors of the walks in progress. See the [module
/// documentation](self).
pub struct CursorTable {
    entries: Mutex<Entries>,
    capacity: AtomicUsize,
    /// Where this process's sequence of cursors starts.
    seed: u64,
}

impl Default for CursorTable {
    fn default() -> Self {
        CursorTable::new(DEFAULT_CURSOR_CAPACITY)
    }
}

/// A bijection of the 64-bit numbers that scatters them (the finalizer of
/// SplitMix64).
fn mix(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

impl CursorTable {
    /// A table that remembers `capacity` cursors (at least one).
    pub fn new(capacity: usize) -> CursorTable {
        // The standard library seeds every `RandomState` from the
        // operating system's random numbers; the time and the process ID
        // are mixed in for good measure.
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(std::process::id());
        if let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            hasher.write_u128(now.as_nanos());
        }
        CursorTable::with_seed(capacity, hasher.finish())
    }

    fn with_seed(capacity: usize, seed: u64) -> CursorTable {
        CursorTable { entries: Mutex::new(Entries::default()), capacity: AtomicUsize::new(capacity.max(1)), seed }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// How many cursors the table remembers at most.
    pub fn capacity(&self) -> usize {
        self.capacity.load(Ordering::Relaxed)
    }

    /// Change the capacity (at least one). A table that holds more forgets
    /// the least recently used the next time a cursor is issued.
    pub fn set_capacity(&self, capacity: usize) {
        self.capacity.store(capacity.max(1), Ordering::Relaxed);
    }

    /// How many cursors the table remembers now.
    pub fn len(&self) -> usize {
        self.lock().by_cursor.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many cursors were forgotten to make room, since the table was
    /// made.
    pub fn forgotten(&self) -> u64 {
        self.lock().forgotten
    }

    /// The key the walk of `cursor` continues after, or `None` if the
    /// table does not know the cursor. Counts as a use of the cursor.
    pub fn resume(&self, cursor: u64) -> Option<Vec<u8>> {
        let mut entries = self.lock();
        let used = entries.tick();
        let entry = entries.by_cursor.get_mut(&cursor)?;
        let before = std::mem::replace(&mut entry.used, used);
        let resume = entry.resume.clone();
        entries.by_use.remove(&before);
        entries.by_use.insert(used, cursor);
        Some(resume)
    }

    /// Record the outcome of a call that was made with the cursor `from`
    /// (`0` for the call that starts a walk) and return the cursor to
    /// reply with.
    ///
    /// With `next` the walk continues after that key: a new cursor is
    /// issued for it, `from` is kept for a repeat of the call, and the
    /// cursor before `from` is forgotten. Without, the walk is finished:
    /// its cursors are forgotten and the reply is `0`.
    pub fn advance(&self, from: u64, next: Option<Vec<u8>>) -> u64 {
        let mut entries = self.lock();
        let Some(resume) = next else {
            if let Some(entry) = entries.remove(from) {
                if let Some(previous) = entry.previous {
                    entries.remove(previous);
                }
            }
            return 0;
        };
        let previous = match entries.by_cursor.get_mut(&from).map(|entry| entry.previous.take()) {
            Some(before) => {
                if let Some(before) = before {
                    entries.remove(before);
                }
                Some(from)
            }
            None => None,
        };
        let cursor = loop {
            entries.issued += 1;
            // 63 bits: a cursor also fits a signed 64-bit integer.
            let candidate = mix(self.seed.wrapping_add(entries.issued.wrapping_mul(0x9E37_79B9_7F4A_7C15))) >> 1;
            if candidate != 0 && !entries.by_cursor.contains_key(&candidate) {
                break candidate;
            }
        };
        let used = entries.tick();
        entries.bytes += resume.len();
        entries.by_cursor.insert(cursor, Entry { resume, previous, used });
        entries.by_use.insert(used, cursor);
        // Make room. The cursor just issued is the most recently used, so
        // it is the last to go, and it stays whatever its size.
        let capacity = self.capacity();
        while entries.by_cursor.len() > 1
            && (entries.by_cursor.len() > capacity || entries.bytes > MAX_CURSOR_TABLE_BYTES)
        {
            let Some((_, &oldest)) = entries.by_use.iter().next() else {
                break;
            };
            entries.remove(oldest);
            entries.forgotten += 1;
        }
        cursor
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_are_decimal_numbers_of_at_most_64_bits() {
        assert_eq!(parse_cursor("0"), Some(0));
        assert_eq!(parse_cursor("00"), Some(0));
        assert_eq!(parse_cursor("17"), Some(17));
        assert_eq!(parse_cursor("18446744073709551615"), Some(u64::MAX));
        for bad in ["", "-1", "+1", " 1", "1 ", "1a", "0x10", "1.0", "1e3", "18446744073709551616", "١"] {
            assert_eq!(parse_cursor(bad), None, "{:?}", bad);
        }
    }

    #[test]
    fn type_names_are_those_of_the_type_command() {
        for key_type in KeyType::ALL {
            assert_eq!(KeyType::from_name(key_type.name()), Some(key_type));
            assert_eq!(KeyType::from_name(&key_type.name().to_uppercase()), Some(key_type));
        }
        assert_eq!(KeyType::from_name("rejson-rl"), Some(KeyType::Json));
        assert_eq!(KeyType::from_name("sortedset"), None);
        assert_eq!(KeyType::from_name(""), None);
        assert!(unknown_type(&"x".repeat(100)).len() < 140);
    }

    #[test]
    fn a_walk_holds_its_cursor_and_the_one_before_and_frees_both_at_the_end() {
        let table = CursorTable::new(100);
        assert_eq!(table.resume(1), None);
        let first = table.advance(0, Some(b"a".to_vec()));
        assert!(first != 0 && first < 1 << 63);
        assert_eq!(table.len(), 1);
        assert_eq!(table.resume(first), Some(b"a".to_vec()));
        let second = table.advance(first, Some(b"b".to_vec()));
        assert!(second != first && second != 0);
        // Both are known: the call with `first` can be repeated.
        assert_eq!(table.len(), 2);
        assert_eq!(table.resume(first), Some(b"a".to_vec()));
        assert_eq!(table.resume(second), Some(b"b".to_vec()));
        let third = table.advance(second, Some(b"c".to_vec()));
        assert_eq!(table.len(), 2);
        assert_eq!(table.resume(first), None);
        assert_eq!(table.resume(second), Some(b"b".to_vec()));
        assert_eq!(table.resume(third), Some(b"c".to_vec()));
        // The end of the walk.
        assert_eq!(table.advance(third, None), 0);
        assert_eq!(table.len(), 0);
        assert_eq!(table.resume(second), None);
        assert_eq!(table.resume(third), None);
        // A walk that ends with its first call leaves nothing.
        assert_eq!(table.advance(0, None), 0);
        assert_eq!(table.len(), 0);
        assert_eq!(table.forgotten(), 0);
        assert_eq!(table.lock().bytes, 0);
    }

    #[test]
    fn a_repeated_call_starts_a_branch_of_its_own() {
        let table = CursorTable::new(100);
        let first = table.advance(0, Some(b"a".to_vec()));
        let second = table.advance(first, Some(b"b".to_vec()));
        // The reply with `second` was lost; the call is made again.
        let again = table.advance(first, Some(b"b".to_vec()));
        assert_ne!(again, second);
        assert_eq!(table.resume(again), Some(b"b".to_vec()));
        assert_eq!(table.resume(second), Some(b"b".to_vec()));
        assert_eq!(table.advance(again, None), 0);
        // `second` is left over until it is the least recently used.
        assert_eq!(table.len(), 1);
        assert_eq!(table.resume(second), Some(b"b".to_vec()));
    }

    #[test]
    fn the_least_recently_used_cursor_is_forgotten_when_the_table_is_full() {
        let table = CursorTable::new(3);
        let a = table.advance(0, Some(b"a".to_vec()));
        let b = table.advance(0, Some(b"b".to_vec()));
        let c = table.advance(0, Some(b"c".to_vec()));
        assert_eq!((table.len(), table.forgotten()), (3, 0));
        // `a` is used, so `b` is the oldest.
        assert!(table.resume(a).is_some());
        let d = table.advance(0, Some(b"d".to_vec()));
        assert_eq!((table.len(), table.forgotten()), (3, 1));
        assert_eq!(table.resume(b), None);
        for known in [a, c, d] {
            assert!(table.resume(known).is_some());
        }
        // A smaller capacity takes effect when the next cursor is issued,
        // and a capacity of zero is one.
        table.set_capacity(0);
        assert_eq!(table.capacity(), 1);
        let e = table.advance(0, Some(b"e".to_vec()));
        assert_eq!((table.len(), table.forgotten()), (1, 4));
        assert_eq!(table.resume(e), Some(b"e".to_vec()));
        assert_eq!(table.lock().bytes, 1);
        assert_eq!(table.lock().by_use.len(), 1);
    }

    #[test]
    fn the_bytes_of_the_keys_are_bounded_as_well() {
        let table = CursorTable::new(1_000_000);
        let big = vec![b'k'; MAX_CURSOR_TABLE_BYTES / 4];
        let cursors: Vec<u64> = (0..6).map(|_| table.advance(0, Some(big.clone()))).collect();
        assert!(table.lock().bytes <= MAX_CURSOR_TABLE_BYTES);
        assert_eq!(table.len(), 4);
        assert_eq!(table.resume(cursors[0]), None);
        assert_eq!(table.resume(cursors[5]).map(|key| key.len()), Some(big.len()));
        // One key larger than the whole bound is still remembered.
        let huge = table.advance(0, Some(vec![b'h'; MAX_CURSOR_TABLE_BYTES + 1]));
        assert_eq!(table.len(), 1);
        assert!(table.resume(huge).is_some());
    }

    #[test]
    fn cursors_do_not_repeat_and_differ_from_one_table_to_the_next() {
        let table = CursorTable::with_seed(1_000_000, 42);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200_000 {
            let cursor = table.advance(0, Some(Vec::new()));
            assert!(cursor != 0 && cursor < 1 << 63);
            assert!(seen.insert(cursor));
        }
        // Another process: another seed. None of its first cursors is one
        // of the 200,000.
        let other = CursorTable::with_seed(1_000_000, 43);
        for _ in 0..10_000 {
            assert!(!seen.contains(&other.advance(0, Some(Vec::new()))));
        }
        // And two tables made the ordinary way do not share a seed.
        assert_ne!(CursorTable::new(1).seed, CursorTable::new(1).seed);
    }

    #[test]
    fn many_threads_can_walk_at_once() {
        let table = std::sync::Arc::new(CursorTable::new(64));
        let threads: Vec<_> = (0..8u8)
            .map(|thread| {
                let table = table.clone();
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        let mut cursor = table.advance(0, Some(vec![thread, 0]));
                        for step in 1..20u8 {
                            assert_eq!(table.resume(cursor), Some(vec![thread, step - 1]));
                            cursor = table.advance(cursor, Some(vec![thread, step]));
                        }
                        assert_eq!(table.advance(cursor, None), 0);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        // Eight walks of two entries each fit in 64: nothing was forgotten
        // and every walk freed what it held.
        assert_eq!((table.len(), table.forgotten()), (0, 0));
        assert_eq!(table.lock().bytes, 0);
    }
}

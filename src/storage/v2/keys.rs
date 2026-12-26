//! Keys of storage format 2, and the errors that name a key.
//!
//! A header record lives at the user key itself, unchanged. Every key whose
//! first byte is NUL is reserved for internal records:
//!
//! | Key bytes | Record | Value |
//! |---|---|---|
//! | `00 64 69 73 6b 64 62 00 66 6f 72 6d 61 74` (`\0diskdb\0format`) | format marker | see [`format`](crate::storage::format) |
//! | `00 64 69 73 6b 64 62 00 6e 65 78 74 5f 63 69 64` (`\0diskdb\0next_cid`) | collection ID high-water mark | `u64` big-endian |
//! | `00 01, cid (8, big-endian), part (1), suffix` | element of the collection `cid` | by type |
//! | `00 02, user key` | directory: the value at this user key is per-element | its `cid`, `u64` big-endian |
//! | `00 03, cid (8, big-endian)` | graveyard: the elements of `cid` await removal | empty |
//!
//! Everything that belongs to one collection sorts inside
//! `[00 01 cid, 00 01 (cid + 1))`, and one part of it inside
//! `[00 01 cid part, 00 01 cid (part + 1))`. A collection ID is never 0 and
//! never `u64::MAX`, so `cid + 1` cannot overflow.

use super::codec::DecodeError;
use crate::error::{DiskDBError, Result};
use crate::storage::format::{is_reserved_key, FORMAT_MARKER_KEY};

/// Error text for a command that names a reserved key. The same text
/// format 1 uses.
pub const RESERVED_KEY_ERROR: &str = "Invalid key: keys starting with a NUL byte are reserved for internal use";

/// The reserved key that holds the collection ID high-water mark.
pub const NEXT_CID_KEY: &[u8] = b"\x00diskdb\x00next_cid";

/// First two bytes of every element key.
pub const ELEMENT_PREFIX: [u8; 2] = [0x00, 0x01];
/// First two bytes of every directory key.
pub const DIRECTORY_PREFIX: [u8; 2] = [0x00, 0x02];
/// First two bytes of every graveyard key.
pub const GRAVEYARD_PREFIX: [u8; 2] = [0x00, 0x03];
/// The first key after the graveyard records.
pub const GRAVEYARD_END: [u8; 2] = [0x00, 0x04];

/// Length of the part of an element key that names its collection:
/// the prefix and the collection ID.
pub const COLLECTION_PREFIX_LEN: usize = 10;
/// Length of an element key before its suffix.
pub const ELEMENT_KEY_FIXED_LEN: usize = 11;

/// Name of the prefix extractor a format-2 database may be opened with.
/// RocksDB stores it in every table file and uses a file's prefix filter
/// only when the name the file was written under is the one in use, so the
/// name must change if [`prefix_of`] or [`prefix_in_domain`] ever does.
pub const PREFIX_EXTRACTOR_NAME: &str = "diskdb.cid.v1";

/// True for the keys that have a prefix: element keys (`00 01`, a
/// collection ID, at least nothing more). Headers, the directory, the
/// graveyard and the reserved records have none, so RocksDB treats a seek to
/// any of them as a total-order seek and keeps no prefix filter entry for
/// them.
///
/// Called by RocksDB, across the C boundary: it must not panic.
pub fn prefix_in_domain(key: &[u8]) -> bool {
    key.len() >= COLLECTION_PREFIX_LEN && key[0] == ELEMENT_PREFIX[0] && key[1] == ELEMENT_PREFIX[1]
}

/// The prefix of an element key: `00 01 cid`, the part that names its
/// collection. RocksDB only asks for the prefix of a key that
/// [`prefix_in_domain`] accepted; any other key is returned whole.
///
/// Called by RocksDB, across the C boundary: it must not panic.
pub fn prefix_of(key: &[u8]) -> &[u8] {
    key.get(..COLLECTION_PREFIX_LEN).unwrap_or(key)
}

/// The part every type keeps its elements in: list items, set members, hash
/// fields, the primary records of a sorted set, stream entries.
pub const PART_MAIN: u8 = 0x00;
/// The score index of a sorted set.
pub const PART_SCORE_INDEX: u8 = 0x01;

/// True if `cid` may name a collection: neither 0 ("none") nor `u64::MAX`
/// (kept free so that `cid + 1` always exists as a range bound).
pub const fn is_valid_cid(cid: u64) -> bool {
    cid != 0 && cid != u64::MAX
}

/// `00 01 cid`: the prefix of every element key of the collection.
pub fn collection_prefix(cid: u64) -> [u8; COLLECTION_PREFIX_LEN] {
    let mut key = [0u8; COLLECTION_PREFIX_LEN];
    key[..2].copy_from_slice(&ELEMENT_PREFIX);
    key[2..].copy_from_slice(&cid.to_be_bytes());
    key
}

/// The half-open key range `[from, to)` that holds every element record of
/// the collection `cid`, whatever its parts. This is the range a teardown
/// deletes.
pub fn collection_range(cid: u64) -> ([u8; COLLECTION_PREFIX_LEN], [u8; COLLECTION_PREFIX_LEN]) {
    debug_assert!(is_valid_cid(cid));
    (collection_prefix(cid), collection_prefix(cid.wrapping_add(1)))
}

/// `00 01 cid part`: the prefix of every element key of one part.
pub fn part_prefix(cid: u64, part: u8) -> [u8; ELEMENT_KEY_FIXED_LEN] {
    let mut key = [0u8; ELEMENT_KEY_FIXED_LEN];
    key[..COLLECTION_PREFIX_LEN].copy_from_slice(&collection_prefix(cid));
    key[COLLECTION_PREFIX_LEN] = part;
    key
}

/// The half-open key range `[from, to)` that holds every element record of
/// one part of the collection `cid`. These are the bounds an iterator over
/// the part must be given.
pub fn part_range(cid: u64, part: u8) -> (Vec<u8>, Vec<u8>) {
    debug_assert!(is_valid_cid(cid));
    let from = part_prefix(cid, part).to_vec();
    let to = match part.checked_add(1) {
        Some(next) => part_prefix(cid, next).to_vec(),
        // The last part ends where the collection ends.
        None => collection_prefix(cid.wrapping_add(1)).to_vec(),
    };
    (from, to)
}

/// The key of one element: `00 01 cid part suffix`. The suffix runs to the
/// end of the key and may be empty.
pub fn element_key(cid: u64, part: u8, suffix: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(ELEMENT_KEY_FIXED_LEN + suffix.len());
    key.extend_from_slice(&part_prefix(cid, part));
    key.extend_from_slice(suffix);
    key
}

/// The key of the directory record of a user key: `00 02 user-key`.
pub fn directory_key(user_key: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(DIRECTORY_PREFIX.len() + user_key.len());
    key.extend_from_slice(&DIRECTORY_PREFIX);
    key.extend_from_slice(user_key);
    key
}

/// The key of the graveyard record of a collection: `00 03 cid`.
pub fn graveyard_key(cid: u64) -> [u8; COLLECTION_PREFIX_LEN] {
    let mut key = [0u8; COLLECTION_PREFIX_LEN];
    key[..2].copy_from_slice(&GRAVEYARD_PREFIX);
    key[2..].copy_from_slice(&cid.to_be_bytes());
    key
}

/// What a key in the database is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyClass<'a> {
    /// A user key: its value is a header record.
    Header,
    /// The format marker.
    Marker,
    /// The collection ID high-water mark.
    NextCid,
    /// An element of a collection.
    Element { cid: u64, part: u8, suffix: &'a [u8] },
    /// The directory record of a user key.
    Directory { user_key: &'a [u8] },
    /// The graveyard record of a collection.
    Graveyard { cid: u64 },
    /// A reserved key this build does not know: one under a second byte it
    /// has no record for, or one too short to be the record its prefix names.
    Unknown,
}

fn cid_at(bytes: &[u8]) -> Option<u64> {
    let mut word = [0u8; 8];
    word.copy_from_slice(bytes.get(..8)?);
    Some(u64::from_be_bytes(word))
}

/// Classify any key of a format-2 database. Never panics.
pub fn classify(key: &[u8]) -> KeyClass<'_> {
    if !is_reserved_key(key) {
        return KeyClass::Header;
    }
    if key == FORMAT_MARKER_KEY {
        return KeyClass::Marker;
    }
    if key == NEXT_CID_KEY {
        return KeyClass::NextCid;
    }
    let rest = &key[2.min(key.len())..];
    match key.get(1) {
        Some(0x01) => match (cid_at(rest), rest.get(8)) {
            (Some(cid), Some(&part)) if is_valid_cid(cid) => KeyClass::Element { cid, part, suffix: &rest[9..] },
            _ => KeyClass::Unknown,
        },
        // A user key never starts with NUL, so neither does what follows
        // the prefix. The empty user key is allowed.
        Some(0x02) if !is_reserved_key(rest) => KeyClass::Directory { user_key: rest },
        Some(0x03) => match cid_at(rest) {
            Some(cid) if rest.len() == 8 && is_valid_cid(cid) => KeyClass::Graveyard { cid },
            _ => KeyClass::Unknown,
        },
        _ => KeyClass::Unknown,
    }
}

/// Refuse a key in the namespace reserved for internal records.
pub fn check_user_key(key: &str) -> Result<()> {
    if is_reserved_key(key.as_bytes()) {
        Err(DiskDBError::Command(RESERVED_KEY_ERROR.to_string()))
    } else {
        Ok(())
    }
}

/// The error for a header record that cannot be decoded.
pub fn corrupt(key: &str, error: DecodeError) -> DiskDBError {
    DiskDBError::Database(format!("Corrupt or unsupported record for key {:?}: {}", key, error))
}

/// The error for a record whose bytes decode but whose content cannot be
/// used, for example text that is not UTF-8.
pub fn corrupt_content(key: &str, reason: &str) -> DiskDBError {
    DiskDBError::Database(format!("Corrupt or unsupported record for key {:?}: {}", key, reason))
}

/// The error for a value stored with the per-element encoding of a type
/// whose per-element encoding this build neither reads nor writes.
pub fn per_element_unsupported(key: &str) -> DiskDBError {
    DiskDBError::Database(format!(
        "Key {:?} is stored with the per-element encoding, which is not supported by this build. \
         Use a newer DiskDB binary to open this database.",
        key
    ))
}

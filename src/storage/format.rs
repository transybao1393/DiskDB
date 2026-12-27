//! On-disk storage format version.
//!
//! Every database carries a marker with two numbers: `format_version`, the
//! format its data is written in, and `min_reader_version`, the oldest format
//! version a binary must understand to read and write that data safely. A
//! purely additive change bumps only `format_version`; a breaking change bumps
//! both, and a binary refuses to open data whose `min_reader_version` is newer
//! than the version it supports. Each future format is expected to come with
//! both a reader and a writer, so that a migration can be run in either
//! direction (upgrade or downgrade); see [`migrate`](super::migrate).

use crate::error::{DiskDBError, Result};
use std::fmt;

/// The newest format this binary can read and write. A database whose
/// `min_reader_version` is above this is refused.
///
/// Version 3 is version 2 with key expiry in use
/// ([`FormatMarker::FORMAT2_WITH_EXPIRY`]): the same layout, readable by
/// every binary that supports version 2.
pub const MAX_SUPPORTED_FORMAT_VERSION: u32 = 3;

/// The newest storage layout `diskdb migrate` converts to and from, and
/// the newest one a new database can be created in.
pub const NEWEST_LAYOUT: u32 = 2;

/// The format a new, empty database is created in, unless format 1 is
/// asked for (`DISKDB_STORAGE_FORMAT=1`, or
/// `StorageOptions::new_database_format`). A database that already exists
/// keeps the format its marker names.
pub const DEFAULT_NEW_FORMAT_VERSION: u32 = 2;

/// The format an unmarked database that already holds data is stamped as.
///
/// Version 1 is one RocksDB entry per user key holding a bincode-serialized
/// `DataType`, plus the marker. Version 0 is the same layout without the
/// marker (everything written before the marker existed), so unmarked data
/// is always version 1 whatever a new database is created in.
pub const CURRENT_FORMAT_VERSION: u32 = 1;

/// Keys starting with this byte are reserved for internal records and are
/// never visible to client commands.
/// Any future key iteration (KEYS, SCAN, ...) must skip this prefix.
pub const RESERVED_KEY_PREFIX: u8 = 0x00;

/// The reserved key that holds the format marker, in the default keyspace.
pub const FORMAT_MARKER_KEY: &[u8] = b"\x00diskdb\x00format";

/// First four bytes of an encoded marker.
pub const FORMAT_MARKER_MAGIC: [u8; 4] = *b"DKDB";

/// Length of an encoded marker: magic, then two little-endian `u32`s.
pub const FORMAT_MARKER_LEN: usize = 12;

/// True if `key` is in the namespace reserved for internal records.
pub fn is_reserved_key(key: &[u8]) -> bool {
    key.first() == Some(&RESERVED_KEY_PREFIX)
}

/// The format marker stored in every database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatMarker {
    /// The format the data is written in.
    pub format_version: u32,
    /// The oldest format version a binary must understand to use the data.
    pub min_reader_version: u32,
}

impl FormatMarker {
    /// The marker of a format-1 database, which is also what an unmarked
    /// database that already holds data is stamped with.
    pub const CURRENT: FormatMarker = FormatMarker {
        format_version: CURRENT_FORMAT_VERSION,
        min_reader_version: CURRENT_FORMAT_VERSION,
    };

    /// The marker of a format-2 database in which a command has given a key
    /// an expiry time: format version 3, still readable by a binary that
    /// supports version 2.
    ///
    /// The change is additive. The layout of every record is that of
    /// format 2, which has had room for an expiry time in each header from
    /// the start, and every format-2 binary hides an expired key and
    /// removes it when a write finds it. What a version-2 binary lacks is
    /// the commands that set, read and clear the time, and its `SET` clears
    /// one as `SET` should.
    ///
    /// A database is marked `(2, 2)` when it is created and re-marked
    /// `(3, 2)` by the first write that stores an expiry time, in the same
    /// batch as that write, so a database that never uses expiry stays
    /// exactly what the first format-2 release wrote.
    pub const FORMAT2_WITH_EXPIRY: FormatMarker = FormatMarker { format_version: 3, min_reader_version: 2 };

    /// True for a marker that the first write of an expiry time re-marks as
    /// [`FormatMarker::FORMAT2_WITH_EXPIRY`]: format-2 data that does not
    /// yet say that it may hold expiry times. A marker that already names
    /// version 3 or later is left as it is.
    pub fn needs_expiry_mark(&self) -> bool {
        self.min_reader_version == 2 && self.format_version < Self::FORMAT2_WITH_EXPIRY.format_version
    }

    /// The marker a new, empty database gets when it is created in format
    /// `version`. Each format so far is a breaking change from the one
    /// before, so its minimum reader version is the format itself.
    pub const fn for_new_database(version: u32) -> FormatMarker {
        FormatMarker { format_version: version, min_reader_version: version }
    }

    /// Encode as magic, `format_version`, `min_reader_version` (little-endian).
    pub fn encode(&self) -> [u8; FORMAT_MARKER_LEN] {
        let mut out = [0u8; FORMAT_MARKER_LEN];
        out[0..4].copy_from_slice(&FORMAT_MARKER_MAGIC);
        out[4..8].copy_from_slice(&self.format_version.to_le_bytes());
        out[8..12].copy_from_slice(&self.min_reader_version.to_le_bytes());
        out
    }

    /// Decode a stored marker, rejecting anything that is not exactly a
    /// well-formed marker.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != FORMAT_MARKER_LEN {
            return Err(DiskDBError::Database(format!(
                "Corrupt storage format marker: expected {} bytes, found {}",
                FORMAT_MARKER_LEN,
                bytes.len()
            )));
        }
        if bytes[0..4] != FORMAT_MARKER_MAGIC {
            return Err(DiskDBError::Database(format!(
                "Corrupt storage format marker: bad magic {:02x?}",
                &bytes[0..4]
            )));
        }
        let word = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        Ok(FormatMarker { format_version: word(4), min_reader_version: word(8) })
    }

    /// True if a binary supporting `supported` may open data with this marker.
    pub fn readable_by(&self, supported: u32) -> bool {
        self.min_reader_version <= supported
    }

    /// Check that this binary may open data with this marker.
    pub fn check_supported(&self) -> Result<()> {
        if self.readable_by(MAX_SUPPORTED_FORMAT_VERSION) {
            Ok(())
        } else {
            Err(DiskDBError::Database(format!(
                "Unsupported storage format: the database is at format version {} and needs a reader \
                 that supports at least format version {}, but this binary supports format version {}. \
                 Use a newer DiskDB binary to open it.",
                self.format_version, self.min_reader_version, MAX_SUPPORTED_FORMAT_VERSION
            )))
        }
    }
}

impl fmt::Display for FormatMarker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "format version {} (minimum reader version {})", self.format_version, self.min_reader_version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmarked_data_is_format_1_and_a_new_database_is_format_2() {
        assert_eq!(CURRENT_FORMAT_VERSION, 1);
        assert_eq!(DEFAULT_NEW_FORMAT_VERSION, 2);
        assert_eq!(MAX_SUPPORTED_FORMAT_VERSION, 3);
        assert_eq!(NEWEST_LAYOUT, 2);
        assert_eq!(FormatMarker::CURRENT, FormatMarker { format_version: 1, min_reader_version: 1 });
        assert_eq!(FormatMarker::for_new_database(1), FormatMarker::CURRENT);
        assert_eq!(FormatMarker::for_new_database(2), FormatMarker { format_version: 2, min_reader_version: 2 });
        assert_eq!(
            FormatMarker::for_new_database(DEFAULT_NEW_FORMAT_VERSION),
            FormatMarker { format_version: 2, min_reader_version: 2 }
        );
    }

    #[test]
    fn encoding_is_magic_then_two_little_endian_u32() {
        let marker = FormatMarker { format_version: 0x0102_0304, min_reader_version: 7 };
        assert_eq!(
            marker.encode(),
            [b'D', b'K', b'D', b'B', 0x04, 0x03, 0x02, 0x01, 0x07, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn encode_decode_round_trips() {
        for (format_version, min_reader_version) in [(1, 1), (2, 1), (2, 2), (u32::MAX, 0), (u32::MAX, u32::MAX)] {
            let marker = FormatMarker { format_version, min_reader_version };
            assert_eq!(FormatMarker::decode(&marker.encode()).unwrap(), marker);
        }
    }

    #[test]
    fn decode_rejects_wrong_length() {
        let good = FormatMarker::CURRENT.encode();
        for bad in [&good[..0], &good[..4], &good[..11]] {
            let err = FormatMarker::decode(bad).unwrap_err().to_string();
            assert!(err.contains("Corrupt storage format marker"), "{}", err);
        }
        let mut long = good.to_vec();
        long.push(0);
        assert!(FormatMarker::decode(&long).is_err());
    }

    #[test]
    fn decode_rejects_bad_magic() {
        let mut bytes = FormatMarker::CURRENT.encode();
        bytes[0] = b'X';
        let err = FormatMarker::decode(&bytes).unwrap_err().to_string();
        assert!(err.contains("bad magic"), "{}", err);
    }

    #[test]
    fn support_check_uses_only_the_minimum_reader_version() {
        assert!(FormatMarker { format_version: 1, min_reader_version: 1 }.check_supported().is_ok());
        assert!(FormatMarker { format_version: 9, min_reader_version: 1 }.check_supported().is_ok());
        assert!(FormatMarker { format_version: 1, min_reader_version: 0 }.check_supported().is_ok());

        assert!(FormatMarker { format_version: 2, min_reader_version: 2 }.check_supported().is_ok());
        assert!(FormatMarker { format_version: 3, min_reader_version: 2 }.check_supported().is_ok());

        assert!(FormatMarker { format_version: 4, min_reader_version: 3 }.check_supported().is_ok());

        let err = FormatMarker { format_version: 5, min_reader_version: 4 }
            .check_supported()
            .unwrap_err()
            .to_string();
        assert!(err.contains("format version 5"), "{}", err);
        assert!(err.contains("at least format version 4"), "{}", err);
        assert!(err.contains("supports format version 3"), "{}", err);
    }

    #[test]
    fn the_first_expiry_time_marks_a_format_2_database_as_version_3() {
        let marked = FormatMarker::FORMAT2_WITH_EXPIRY;
        assert_eq!(marked, FormatMarker { format_version: 3, min_reader_version: 2 });
        assert_eq!(marked.encode(), *b"DKDB\x03\x00\x00\x00\x02\x00\x00\x00");
        // A binary that supports version 2 still opens it.
        assert!(marked.readable_by(2));
        assert!(FormatMarker::for_new_database(2).needs_expiry_mark());
        assert!(!marked.needs_expiry_mark());
        // Format-1 data has nowhere to keep an expiry time, and a marker
        // from a later version is not taken back to 3.
        assert!(!FormatMarker::for_new_database(1).needs_expiry_mark());
        assert!(!FormatMarker { format_version: 2, min_reader_version: 1 }.needs_expiry_mark());
        assert!(!FormatMarker { format_version: 4, min_reader_version: 2 }.needs_expiry_mark());
        assert!(!FormatMarker { format_version: 4, min_reader_version: 3 }.needs_expiry_mark());
    }

    #[test]
    fn reserved_keys_start_with_nul() {
        assert!(is_reserved_key(FORMAT_MARKER_KEY));
        assert!(is_reserved_key(b"\x00"));
        assert!(is_reserved_key(b"\x00anything"));
        assert!(!is_reserved_key(b""));
        assert!(!is_reserved_key(b"key"));
        assert!(!is_reserved_key(b"k\x00ey"));
    }
}

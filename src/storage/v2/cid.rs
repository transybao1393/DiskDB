//! Collection IDs: the number that the element records of one per-element
//! collection are stored under.
//!
//! An ID is given to a collection when it is converted to the per-element
//! encoding and is never given to another one, not even after the first is
//! deleted or after a crash. That is what makes it safe for a reader to use
//! an ID it read from a header without holding a lock: the ID can stop
//! naming anything, but it can never come to name something else.
//!
//! The record at [`NEXT_CID_KEY`] holds `R`, a `u64`
//! big-endian: every ID below `R` may have been handed out, and no ID at or
//! above `R` has. IDs are reserved [`CID_BLOCK`] at a time: before the first
//! ID of a block is handed out, `R` is moved past the whole block with a
//! write of its own that is synced to disk whatever the sync mode. A process
//! that dies loses the unused rest of its block and nothing else; the next
//! open starts at the stored `R`.
//!
//! The reservation is not part of the batch of the command that needed the
//! ID, and does not need to be: a reservation without the command is a few
//! skipped IDs, and the command cannot be written before its reservation,
//! because the write-ahead log is recovered as a prefix.

use super::keys::NEXT_CID_KEY;
use crate::error::{DiskDBError, Result};
use rocksdb::{WriteOptions, DB};
use std::sync::{Arc, Mutex};

/// How many IDs one reservation covers.
pub const CID_BLOCK: u64 = 1024;

/// The first ID a new database hands out. 0 means "none".
pub const FIRST_CID: u64 = 1;

/// Encode the value of the record at [`NEXT_CID_KEY`].
pub fn encode_next_cid(next: u64) -> [u8; 8] {
    next.to_be_bytes()
}

/// Decode the value of the record at [`NEXT_CID_KEY`]: 8 bytes, big-endian,
/// at least [`FIRST_CID`]. Anything else is `None`.
pub fn decode_next_cid(bytes: &[u8]) -> Option<u64> {
    let word: [u8; 8] = bytes.try_into().ok()?;
    let next = u64::from_be_bytes(word);
    (next >= FIRST_CID).then_some(next)
}

struct Reservation {
    /// The next ID to hand out.
    next: u64,
    /// The stored high-water mark: IDs below it are reserved.
    limit: u64,
}

/// Hands out collection IDs.
pub struct CidAllocator {
    db: Arc<DB>,
    // Never held across an await: `allocate` is synchronous.
    reservation: Mutex<Reservation>,
}

impl CidAllocator {
    /// Read the high-water mark. Nothing is written until the first ID is
    /// asked for.
    pub fn open(db: Arc<DB>) -> Result<CidAllocator> {
        let stored = match db.get_pinned(NEXT_CID_KEY)? {
            Some(bytes) => decode_next_cid(&bytes).ok_or_else(|| {
                DiskDBError::Database(format!(
                    "Corrupt collection ID record: expected 8 bytes holding a number above 0, found {:02x?}",
                    &bytes[..]
                ))
            })?,
            None => FIRST_CID,
        };
        Ok(CidAllocator { db, reservation: Mutex::new(Reservation { next: stored, limit: stored }) })
    }

    /// A collection ID that no collection has had before.
    pub fn allocate(&self) -> Result<u64> {
        let mut reservation = self.reservation.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if reservation.next == reservation.limit {
            // `u64::MAX` is never an ID, so the mark stays below it.
            let new_limit = reservation
                .limit
                .checked_add(CID_BLOCK)
                .filter(|new_limit| *new_limit < u64::MAX)
                .ok_or_else(|| DiskDBError::Database("Collection ID space exhausted".to_string()))?;
            // Durable before any ID of the block is used, whatever the sync
            // mode of ordinary writes.
            let mut sync = WriteOptions::default();
            sync.set_sync(true);
            self.db.put_opt(NEXT_CID_KEY, encode_next_cid(new_limit), &sync)?;
            reservation.limit = new_limit;
        }
        let cid = reservation.next;
        reservation.next += 1;
        Ok(cid)
    }

    /// The stored high-water mark: every ID handed out so far is below it.
    pub fn reserved_below(&self) -> u64 {
        self.reservation.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).limit
    }
}

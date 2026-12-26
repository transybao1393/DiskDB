//! Reading the element records of a per-element collection.
//!
//! [`PartScan`] walks the records of one part of one collection in key
//! order. Its iterator is bounded on both sides by the part's key range
//! (`[00 01 cid part, 00 01 cid part+1)`), so it can never return a record
//! of another part, of another collection or of a user key, whatever the
//! caller seeks to.
//!
//! Every iterator over element records in this module tree is made here,
//! and this is the one place that chooses between a prefix seek and a
//! total-order seek ([`SeekMode`]) for scans inside a collection. A
//! format-2 database may be open with a prefix extractor
//! ([`keys::prefix_of`]); an iterator of such a database that is not told
//! to seek in total order may skip any table file whose filter does not
//! hold the prefix of the key it is sent to, so it sees only the keys of
//! that one prefix.

use super::churn::ScanWatch;
use super::keys;
use crate::error::Result;
use rocksdb::{DBRawIterator, ReadOptions, Snapshot, DB};

/// A cursor over the element records of one part of one collection.
///
/// It starts unpositioned: call [`first`](PartScan::first),
/// [`last`](PartScan::last), [`seek`](PartScan::seek) or
/// [`seek_for_prev`](PartScan::seek_for_prev), then read
/// [`current`](PartScan::current) and move with [`next`](PartScan::next) or
/// [`prev`](PartScan::prev).
pub struct PartScan<'a> {
    iterator: DBRawIterator<'a>,
    cid: u64,
    part: u8,
    /// Times the cursor was positioned or moved.
    steps: u64,
    /// Set for the scans of an engine that compacts churned collections:
    /// told how the scan went when the scan is dropped.
    watch: Option<ScanWatch>,
}

impl Drop for PartScan<'_> {
    fn drop(&mut self) {
        if let Some(watch) = &self.watch {
            watch.end(self.steps);
        }
    }
}

/// How a [`PartScan`] positions its iterator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SeekMode {
    /// Every table file and memtable is searched. Correct whatever options
    /// the database is open with, and the default.
    #[default]
    TotalOrder,
    /// Table files and memtables whose prefix filter does not hold the
    /// collection's prefix are skipped. Only for a database that is open
    /// with the format-2 prefix extractor: every key a scan can return and
    /// every key it seeks to then lie in the one prefix `00 01 cid`. On a
    /// database without the extractor it is the same as
    /// [`SeekMode::TotalOrder`].
    Prefix,
}

fn bounded(cid: u64, part: u8, mode: SeekMode) -> ReadOptions {
    let (from, to) = keys::part_range(cid, part);
    let mut options = ReadOptions::default();
    options.set_iterate_lower_bound(from);
    options.set_iterate_upper_bound(to);
    // `last` positions the iterator by seeking backwards from the upper
    // bound. For every part but the last one the bound is a key of the same
    // collection, so of the same prefix. The upper bound of part `ff` is
    // the first key of the next collection, which has another prefix: a
    // prefix seek to it could skip the very files that hold this part.
    if mode == SeekMode::TotalOrder || part == u8::MAX {
        options.set_total_order_seek(true);
    }
    options
}

impl<'a> PartScan<'a> {
    /// Scan the latest state of the database. The iterator is a consistent
    /// view as of its creation.
    ///
    /// The scan seeks in total order, which is right for any database. The
    /// engine uses [`PartScan::with_mode`].
    pub fn new(db: &'a DB, cid: u64, part: u8) -> PartScan<'a> {
        PartScan::with_mode(db, cid, part, SeekMode::TotalOrder)
    }

    /// [`PartScan::new`] with the seek mode chosen by the caller, who must
    /// know that the database is open with the format-2 prefix extractor
    /// before asking for [`SeekMode::Prefix`].
    pub fn with_mode(db: &'a DB, cid: u64, part: u8, mode: SeekMode) -> PartScan<'a> {
        PartScan { iterator: db.raw_iterator_opt(bounded(cid, part, mode)), cid, part, steps: 0, watch: None }
    }

    /// A scan for the background look at a collection: total order, and
    /// the blocks it reads do not displace others from the block cache.
    pub(crate) fn unobserved(db: &'a DB, cid: u64, part: u8) -> PartScan<'a> {
        let mut options = bounded(cid, part, SeekMode::TotalOrder);
        options.fill_cache(false);
        PartScan { iterator: db.raw_iterator_opt(options), cid, part, steps: 0, watch: None }
    }

    /// Have `watch` told what this scan stepped over. The watch must have
    /// been begun on this thread just before the scan was made.
    pub(crate) fn watched(mut self, watch: ScanWatch) -> PartScan<'a> {
        self.watch = Some(watch);
        self
    }

    /// Scan the state a snapshot holds, for a reader that must see the
    /// element records exactly as they were when it read the header through
    /// the same snapshot.
    pub fn in_snapshot(snapshot: &'a Snapshot<'a>, cid: u64, part: u8) -> PartScan<'a> {
        PartScan::in_snapshot_with_mode(snapshot, cid, part, SeekMode::TotalOrder)
    }

    /// [`PartScan::in_snapshot`] with the seek mode chosen by the caller
    /// (see [`PartScan::with_mode`]).
    pub fn in_snapshot_with_mode(snapshot: &'a Snapshot<'a>, cid: u64, part: u8, mode: SeekMode) -> PartScan<'a> {
        PartScan { iterator: snapshot.raw_iterator_opt(bounded(cid, part, mode)), cid, part, steps: 0, watch: None }
    }

    /// Move to the first record of the part.
    pub fn first(&mut self) {
        self.steps += 1;
        self.iterator.seek(keys::part_prefix(self.cid, self.part));
    }

    /// Move to the last record of the part.
    pub fn last(&mut self) {
        // The upper bound makes this the last record below it: RocksDB
        // turns it into a backward seek from the bound (see `bounded` for
        // what that means under a prefix extractor).
        self.steps += 1;
        self.iterator.seek_to_last();
    }

    /// Move to the first record whose suffix is at or after `suffix`.
    pub fn seek(&mut self, suffix: &[u8]) {
        self.steps += 1;
        self.iterator.seek(keys::element_key(self.cid, self.part, suffix));
    }

    /// Move to the last record whose suffix is at or before `suffix`.
    pub fn seek_for_prev(&mut self, suffix: &[u8]) {
        self.steps += 1;
        self.iterator.seek_for_prev(keys::element_key(self.cid, self.part, suffix));
    }

    pub fn next(&mut self) {
        self.steps += 1;
        self.iterator.next();
    }

    pub fn prev(&mut self) {
        self.steps += 1;
        self.iterator.prev();
    }

    /// The record the cursor is on, as `(suffix, value)`, or `None` when it
    /// has moved past either end of the part. An I/O error is an error, not
    /// an end.
    pub fn current(&self) -> Result<Option<(&[u8], &[u8])>> {
        if !self.iterator.valid() {
            self.iterator.status()?;
            return Ok(None);
        }
        match (self.iterator.key(), self.iterator.value()) {
            (Some(key), Some(value)) => {
                // The bounds guarantee the prefix; a key that somehow lacks
                // it ends the scan instead of being misread.
                let prefix = keys::part_prefix(self.cid, self.part);
                Ok(key.strip_prefix(&prefix[..]).map(|suffix| (suffix, value)))
            }
            _ => Ok(None),
        }
    }
}

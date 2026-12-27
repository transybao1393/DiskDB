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
use super::txn::{self, PartView};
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
    /// Set for a scan inside a transaction that has written to this part:
    /// the cursor then walks the transaction's records and the database's
    /// as one sequence.
    merge: Option<Merge>,
}

/// The transaction's side of a merged scan, and where the merged cursor is.
///
/// Two cursors move together: the iterator over the database and `index`
/// into `view.entries`. Going forward, each is on its first record at or
/// after the merged position, and the one that does not hold the current
/// record is past it; going backward the same holds mirrored. A record of
/// the transaction hides the database's record of the same suffix, and a
/// delete of the transaction hides it without showing anything.
struct Merge {
    view: PartView,
    /// The entry the transaction's cursor is on; out of range at either end.
    index: isize,
    forward: bool,
    on: On,
}

/// Which side holds the record the merged cursor is on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum On {
    /// Neither: the cursor is unpositioned or past an end.
    Nothing,
    Database,
    Transaction,
}

impl Merge {
    fn entry(&self) -> Option<&(Vec<u8>, Option<Vec<u8>>)> {
        usize::try_from(self.index).ok().and_then(|index| self.view.entries.get(index))
    }

    /// The index of the first entry whose suffix is at or after `suffix`.
    fn lower_bound(&self, suffix: &[u8]) -> isize {
        self.view.entries.partition_point(|(entry, _)| entry.as_slice() < suffix) as isize
    }

    /// The index of the first entry whose suffix is after `suffix`.
    fn upper_bound(&self, suffix: &[u8]) -> isize {
        self.view.entries.partition_point(|(entry, _)| entry.as_slice() <= suffix) as isize
    }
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
        PartScan { iterator: db.raw_iterator_opt(bounded(cid, part, mode)), cid, part, steps: 0, watch: None, merge: None }
    }

    /// A scan for the background look at a collection: total order, and
    /// the blocks it reads do not displace others from the block cache.
    pub(crate) fn unobserved(db: &'a DB, cid: u64, part: u8) -> PartScan<'a> {
        let mut options = bounded(cid, part, SeekMode::TotalOrder);
        options.fill_cache(false);
        PartScan { iterator: db.raw_iterator_opt(options), cid, part, steps: 0, watch: None, merge: None }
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
        PartScan { iterator: snapshot.raw_iterator_opt(bounded(cid, part, mode)), cid, part, steps: 0, watch: None, merge: None }
    }

    /// See what the transaction whose command this thread is planning has
    /// written to this part, merged with the database's records. Outside a
    /// transaction, and for a part it has not touched, nothing changes.
    pub(crate) fn overlaid(mut self) -> PartScan<'a> {
        if !txn::active() {
            return self;
        }
        let (from, to) = keys::part_range(self.cid, self.part);
        self.merge = txn::part(&from, &to, keys::ELEMENT_KEY_FIXED_LEN)
            .map(|view| Merge { view, index: -1, forward: true, on: On::Nothing });
        self
    }

    /// The suffix of the record the database's iterator is on. `None` past
    /// either end, and always in a collection the transaction removed.
    fn stored_suffix(&self) -> Option<&[u8]> {
        if self.merge.as_ref().is_some_and(|merge| merge.view.removed) || !self.iterator.valid() {
            return None;
        }
        let prefix = keys::part_prefix(self.cid, self.part);
        self.iterator.key().and_then(|key| key.strip_prefix(&prefix[..]))
    }

    /// With both cursors on their first record at or after the wanted
    /// position, find the first record of the two that exists.
    fn settle_forward(&mut self) {
        use std::cmp::Ordering;
        loop {
            let Some(merge) = &self.merge else { return };
            let order = match (self.stored_suffix(), merge.entry()) {
                (None, None) => {
                    self.set_on(On::Nothing);
                    return;
                }
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(stored), Some((pending, _))) => stored.cmp(pending.as_slice()),
            };
            if order == Ordering::Less {
                self.set_on(On::Database);
                return;
            }
            let shown = merge.entry().is_some_and(|(_, value)| value.is_some());
            if order == Ordering::Equal {
                // Hidden by the transaction's record of the same suffix.
                self.iterator.next();
            }
            if shown {
                self.set_on(On::Transaction);
                return;
            }
            // A delete: step over it.
            if let Some(merge) = &mut self.merge {
                merge.index += 1;
            }
        }
    }

    /// [`PartScan::settle_forward`], mirrored.
    fn settle_backward(&mut self) {
        use std::cmp::Ordering;
        loop {
            let Some(merge) = &self.merge else { return };
            let order = match (self.stored_suffix(), merge.entry()) {
                (None, None) => {
                    self.set_on(On::Nothing);
                    return;
                }
                (Some(_), None) => Ordering::Greater,
                (None, Some(_)) => Ordering::Less,
                (Some(stored), Some((pending, _))) => stored.cmp(pending.as_slice()),
            };
            if order == Ordering::Greater {
                self.set_on(On::Database);
                return;
            }
            let shown = merge.entry().is_some_and(|(_, value)| value.is_some());
            if order == Ordering::Equal {
                self.iterator.prev();
            }
            if shown {
                self.set_on(On::Transaction);
                return;
            }
            if let Some(merge) = &mut self.merge {
                merge.index -= 1;
            }
        }
    }

    fn set_on(&mut self, on: On) {
        if let Some(merge) = &mut self.merge {
            merge.on = on;
        }
    }

    /// The suffix of the record the merged cursor is on.
    fn merged_suffix(&self) -> Option<Vec<u8>> {
        let merge = self.merge.as_ref()?;
        match merge.on {
            On::Nothing => None,
            On::Database => self.stored_suffix().map(<[u8]>::to_vec),
            On::Transaction => merge.entry().map(|(suffix, _)| suffix.clone()),
        }
    }

    /// Move to the first record of the part.
    pub fn first(&mut self) {
        self.steps += 1;
        self.iterator.seek(keys::part_prefix(self.cid, self.part));
        if let Some(merge) = &mut self.merge {
            merge.index = 0;
            merge.forward = true;
            self.settle_forward();
        }
    }

    /// Move to the last record of the part.
    pub fn last(&mut self) {
        // The upper bound makes this the last record below it: RocksDB
        // turns it into a backward seek from the bound (see `bounded` for
        // what that means under a prefix extractor).
        self.steps += 1;
        self.iterator.seek_to_last();
        if let Some(merge) = &mut self.merge {
            merge.index = merge.view.entries.len() as isize - 1;
            merge.forward = false;
            self.settle_backward();
        }
    }

    /// Move to the first record whose suffix is at or after `suffix`.
    pub fn seek(&mut self, suffix: &[u8]) {
        self.steps += 1;
        self.iterator.seek(keys::element_key(self.cid, self.part, suffix));
        if let Some(merge) = &mut self.merge {
            merge.index = merge.lower_bound(suffix);
            merge.forward = true;
            self.settle_forward();
        }
    }

    /// Move to the last record whose suffix is at or before `suffix`.
    pub fn seek_for_prev(&mut self, suffix: &[u8]) {
        self.steps += 1;
        self.iterator.seek_for_prev(keys::element_key(self.cid, self.part, suffix));
        if let Some(merge) = &mut self.merge {
            merge.index = merge.upper_bound(suffix) - 1;
            merge.forward = false;
            self.settle_backward();
        }
    }

    pub fn next(&mut self) {
        self.steps += 1;
        let Some(merge) = &self.merge else {
            self.iterator.next();
            return;
        };
        let (on, forward) = (merge.on, merge.forward);
        if on == On::Nothing {
            return;
        }
        if forward {
            match on {
                On::Database => self.iterator.next(),
                _ => {
                    if let Some(merge) = &mut self.merge {
                        merge.index += 1;
                    }
                }
            }
        } else {
            // The cursors were moving backward: put both just after the
            // current record.
            let Some(current) = self.merged_suffix() else { return };
            let key = keys::element_key(self.cid, self.part, &current);
            self.iterator.seek(&key);
            if self.iterator.valid() && self.iterator.key() == Some(&key[..]) {
                self.iterator.next();
            }
            if let Some(merge) = &mut self.merge {
                merge.index = merge.upper_bound(&current);
                merge.forward = true;
            }
        }
        self.settle_forward();
    }

    pub fn prev(&mut self) {
        self.steps += 1;
        let Some(merge) = &self.merge else {
            self.iterator.prev();
            return;
        };
        let (on, forward) = (merge.on, merge.forward);
        if on == On::Nothing {
            return;
        }
        if !forward {
            match on {
                On::Database => self.iterator.prev(),
                _ => {
                    if let Some(merge) = &mut self.merge {
                        merge.index -= 1;
                    }
                }
            }
        } else {
            let Some(current) = self.merged_suffix() else { return };
            let key = keys::element_key(self.cid, self.part, &current);
            self.iterator.seek_for_prev(&key);
            if self.iterator.valid() && self.iterator.key() == Some(&key[..]) {
                self.iterator.prev();
            }
            if let Some(merge) = &mut self.merge {
                merge.index = merge.lower_bound(&current) - 1;
                merge.forward = false;
            }
        }
        self.settle_backward();
    }

    /// The record the cursor is on, as `(suffix, value)`, or `None` when it
    /// has moved past either end of the part. An I/O error is an error, not
    /// an end.
    pub fn current(&self) -> Result<Option<(&[u8], &[u8])>> {
        if !self.iterator.valid() {
            self.iterator.status()?;
        }
        if let Some(merge) = &self.merge {
            return Ok(match merge.on {
                On::Nothing => None,
                On::Database => self.stored_suffix().zip(self.iterator.value()),
                On::Transaction => match merge.entry() {
                    Some((suffix, Some(value))) => Some((suffix.as_slice(), value.as_slice())),
                    _ => None,
                },
            });
        }
        if !self.iterator.valid() {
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

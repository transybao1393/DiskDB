//! Transactions on a format-2 database: the commands of one `EXEC`, run one
//! after the other and written as one batch.
//!
//! A command decides its reply and its changes from what it reads
//! ([`V2Engine::plan`]) and nothing is written until the batch it returns
//! is. Inside a transaction a later command must see what an earlier one
//! decided to write, although none of it is in the database yet. So the
//! operations of every batch a command of the transaction returns are read
//! from the batch's bytes ([`batch_ops`](super::batch_ops)) and kept in an
//! [`Overlay`], and every read of the engine looks there first:
//!
//! - a put or a delete of a key is what a read of that key finds;
//! - a range delete removes what the overlay holds inside the range, and
//!   the range is remembered: a read inside it finds nothing, whatever the
//!   database holds;
//! - a scan of one part of a collection merges the overlay's records of
//!   that part with the database's ([`PartScan`](super::elements::PartScan)).
//!
//! With that, the overlay over the database is what the database will hold
//! once the batches are written in order, which is what the commit does:
//! the batches are joined into one and written once, so after a crash
//! either every command of the transaction has been applied or none has.
//!
//! # Where the overlay lives
//!
//! `plan` is synchronous: a command reads and decides on one thread without
//! giving it up. While a command of a transaction is being planned, the
//! overlay is in a thread-local slot ([`Scope`]); it is put there just
//! before `plan` and taken out just after, also when `plan` panics. Reads
//! of other threads (other commands cannot run: `EXEC` holds the
//! executor's world lock; but the background threads of the engine can)
//! never see it, and nothing on the shared engine says "a transaction is
//! running".

use super::batch_ops::{self, Joined, Op};
use super::changes::Effects;
use super::header::Header;
use super::{keys, V2Engine};
use crate::error::Result;
use crate::protocol::{Request, Response};
use crate::storage::format::{self, FormatMarker, FORMAT_MARKER_KEY};
use rocksdb::WriteBatch;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Bound;

/// What the commands of a transaction have decided to write so far.
#[derive(Default)]
pub(crate) struct Overlay {
    /// The last put (`Some`) or delete (`None`) of each key.
    records: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// The ranges removed by range deletes, `[from, to)`. Each is the key
    /// range of one collection ID, and IDs are never used twice, so nothing
    /// is put inside a range after it was removed.
    removed: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Overlay {
    fn apply(&mut self, op: Op<'_>) {
        match op {
            Op::Put(key, value) => {
                self.records.insert(key.to_vec(), Some(value.to_vec()));
            }
            Op::Delete(key) => {
                self.records.insert(key.to_vec(), None);
            }
            Op::DeleteRange(from, to) => {
                if from >= to {
                    return;
                }
                let inside: Vec<Vec<u8>> = self
                    .records
                    .range::<[u8], _>((Bound::Included(from), Bound::Excluded(to)))
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in inside {
                    self.records.remove(&key);
                }
                self.removed.push((from.to_vec(), to.to_vec()));
            }
        }
    }

    fn is_removed(&self, key: &[u8]) -> bool {
        self.removed.iter().any(|(from, to)| from.as_slice() <= key && key < to.as_slice())
    }

    fn seen(&self, key: &[u8]) -> Seen {
        match self.records.get(key) {
            Some(Some(value)) => Seen::Value(value.clone()),
            Some(None) => Seen::Deleted,
            None if self.is_removed(key) => Seen::Deleted,
            None => Seen::Unknown,
        }
    }
}

/// What a transaction knows about one key.
pub(crate) enum Seen {
    /// Nothing: the database has the answer. Also the answer outside a
    /// transaction.
    Unknown,
    /// A command of the transaction removed it.
    Deleted,
    /// A command of the transaction stored this.
    Value(Vec<u8>),
}

/// What a transaction knows about one part of a collection.
pub(crate) struct PartView {
    /// The transaction's puts (`Some`) and deletes (`None`) in the part,
    /// by suffix, in ascending order.
    pub(crate) entries: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// True if the transaction removed the whole collection: the records
    /// the database holds in the part are gone.
    pub(crate) removed: bool,
}

thread_local! {
    /// The overlay of the transaction whose command this thread is
    /// planning. See the module documentation.
    static ACTIVE: RefCell<Option<Overlay>> = const { RefCell::new(None) };
}

/// Keeps an overlay in the thread's slot for as long as it lives.
struct Scope;

impl Scope {
    fn enter(overlay: Overlay) -> Scope {
        ACTIVE.with(|active| *active.borrow_mut() = Some(overlay));
        Scope
    }

    fn leave(self) -> Overlay {
        ACTIVE.with(|active| active.borrow_mut().take()).unwrap_or_default()
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        // After `leave` the slot is empty already. This is for a panic
        // between `enter` and `leave`: the thread goes on to run other
        // commands, which must not read a dead transaction's writes.
        ACTIVE.with(|active| active.borrow_mut().take());
    }
}

/// True while this thread is planning a command of a transaction.
pub(crate) fn active() -> bool {
    ACTIVE.with(|active| active.borrow().is_some())
}

/// What the transaction this thread is planning a command of, if any,
/// knows about `key`.
pub(crate) fn seen(key: &[u8]) -> Seen {
    ACTIVE.with(|active| match &*active.borrow() {
        Some(overlay) => overlay.seen(key),
        None => Seen::Unknown,
    })
}

/// What the transaction this thread is planning a command of knows about
/// the part of a collection whose keys are `[from, to)` and begin with
/// `prefix_len` bytes that are not part of a suffix. `None` outside a
/// transaction, and when the transaction knows nothing about the part.
pub(crate) fn part(from: &[u8], to: &[u8], prefix_len: usize) -> Option<PartView> {
    ACTIVE.with(|active| {
        let active = active.borrow();
        let overlay = active.as_ref()?;
        let entries: Vec<(Vec<u8>, Option<Vec<u8>>)> = overlay
            .records
            .range::<[u8], _>((Bound::Included(from), Bound::Excluded(to)))
            .filter_map(|(key, value)| Some((key.get(prefix_len..)?.to_vec(), value.clone())))
            .collect();
        let removed = overlay.is_removed(from);
        if entries.is_empty() && !removed {
            return None;
        }
        Some(PartView { entries, removed })
    })
}

/// The commands of one `EXEC` on a format-2 database.
///
/// Whoever holds one must keep every other command and the expiry sweeper
/// from running on the database until it is committed or dropped: what a
/// command of the transaction read must still be there when the batch is
/// written. The executor's world lock does that.
pub(crate) struct V2Transaction<'e> {
    engine: &'e V2Engine,
    /// The time every command of the transaction sees.
    now: u64,
    overlay: Overlay,
    batch: Joined,
    /// What the batch of each command did, in order.
    effects: Vec<Effects>,
}

impl<'e> V2Transaction<'e> {
    pub(crate) fn begin(engine: &'e V2Engine, now: u64) -> V2Transaction<'e> {
        V2Transaction { engine, now, overlay: Overlay::default(), batch: Joined::default(), effects: Vec::new() }
    }

    /// Run one command: its reply, with its changes kept for the commit
    /// and visible to the commands that follow.
    pub(crate) fn execute(&mut self, request: Request) -> Result<Response> {
        let scope = Scope::enter(std::mem::take(&mut self.overlay));
        let planned = self.engine.plan(request, self.now);
        self.overlay = scope.leave();
        let outcome = planned?;
        if let Some(batch) = outcome.batch {
            self.add(&batch)?;
            self.effects.push(outcome.effects);
        }
        Ok(outcome.reply)
    }

    fn add(&mut self, batch: &WriteBatch) -> Result<()> {
        let data = batch.data();
        // Read first: a batch that cannot be read changes nothing.
        let ops = batch_ops::operations(data)?;
        self.batch.add(data)?;
        for op in ops {
            self.overlay.apply(op);
        }
        Ok(())
    }

    /// The number of keys that hold a value, as `DBSIZE` counts them, with
    /// the changes of the transaction so far: the count of the database,
    /// corrected by every key the transaction has put or deleted.
    pub(crate) fn key_count(&self) -> Result<u64> {
        let live = |key: &[u8], record: Option<&[u8]>| -> Result<bool> {
            match record {
                None => Ok(false),
                Some(record) => {
                    let header =
                        Header::decode(record).map_err(|e| keys::corrupt(&String::from_utf8_lossy(key), e))?;
                    Ok(!header.is_expired(self.now))
                }
            }
        };
        let mut count = crate::storage::rocksdb_storage::count_user_keys(&self.engine.db, true, self.now)?;
        for (key, pending) in &self.overlay.records {
            if format::is_reserved_key(key) {
                continue;
            }
            let stored = self.engine.db.get_pinned(key)?;
            let before = live(key, stored.as_deref())?;
            let after = live(key, pending.as_deref())?;
            match (before, after) {
                (false, true) => count += 1,
                (true, false) => count = count.saturating_sub(1),
                _ => {}
            }
        }
        Ok(count)
    }

    /// Write everything the commands of the transaction decided, as one
    /// batch. A transaction that changed nothing writes nothing.
    pub(crate) async fn commit(self) -> Result<()> {
        let V2Transaction { engine, mut batch, effects, .. } = self;
        if batch.is_empty() {
            return Ok(());
        }
        let stores_expiry = effects.iter().any(|effects| effects.expiry_writes > 0);
        let marks = engine.must_mark_expiry(stores_expiry);
        if marks {
            let mut marker = WriteBatch::default();
            marker.put(FORMAT_MARKER_KEY, FormatMarker::FORMAT2_WITH_EXPIRY.encode());
            batch.add(marker.data())?;
        }
        engine.writer.write(batch.into_batch()).await?;
        engine.marked_expiry(marks);
        for effects in &effects {
            engine.written(effects);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(overlay: &mut Overlay, key: &[u8], value: &[u8]) {
        overlay.apply(Op::Put(key, value));
    }

    #[test]
    fn a_later_operation_wins_and_a_range_delete_is_remembered() {
        let mut overlay = Overlay::default();
        assert!(matches!(overlay.seen(b"a"), Seen::Unknown));
        put(&mut overlay, b"a", b"1");
        assert!(matches!(overlay.seen(b"a"), Seen::Value(value) if value == b"1"));
        overlay.apply(Op::Delete(b"a"));
        assert!(matches!(overlay.seen(b"a"), Seen::Deleted));

        put(&mut overlay, b"m1", b"x");
        put(&mut overlay, b"m2", b"x");
        put(&mut overlay, b"n", b"x");
        overlay.apply(Op::DeleteRange(b"m", b"n"));
        // What the transaction had put there, and what only the database
        // holds there, are both gone; the end of the range is not.
        assert!(matches!(overlay.seen(b"m1"), Seen::Deleted));
        assert!(matches!(overlay.seen(b"m7"), Seen::Deleted));
        assert!(matches!(overlay.seen(b"n"), Seen::Value(_)));
        assert!(matches!(overlay.seen(b"l"), Seen::Unknown));
    }

    #[test]
    fn the_slot_is_empty_outside_a_scope_and_after_a_panic() {
        assert!(!active());
        let mut overlay = Overlay::default();
        put(&mut overlay, b"k", b"v");
        let scope = Scope::enter(overlay);
        assert!(active());
        assert!(matches!(seen(b"k"), Seen::Value(_)));
        let overlay = scope.leave();
        assert!(!active());
        assert!(matches!(seen(b"k"), Seen::Unknown));

        let panicked = std::panic::catch_unwind(move || {
            let _scope = Scope::enter(overlay);
            panic!("a command panicked");
        });
        assert!(panicked.is_err());
        assert!(!active());
    }

    #[test]
    fn a_part_view_holds_the_suffixes_of_the_part_only() {
        let (from, to) = keys::part_range(7, keys::PART_MAIN);
        let mut overlay = Overlay::default();
        put(&mut overlay, &keys::element_key(7, keys::PART_MAIN, b"b"), b"2");
        overlay.apply(Op::Delete(&keys::element_key(7, keys::PART_MAIN, b"a")));
        put(&mut overlay, &keys::element_key(7, keys::PART_SCORE_INDEX, b"z"), b"");
        put(&mut overlay, &keys::element_key(8, keys::PART_MAIN, b"c"), b"3");
        let scope = Scope::enter(overlay);
        let view = part(&from, &to, keys::ELEMENT_KEY_FIXED_LEN).unwrap();
        assert_eq!(view.entries, vec![(b"a".to_vec(), None), (b"b".to_vec(), Some(b"2".to_vec()))]);
        assert!(!view.removed);
        let (from, to) = keys::part_range(9, keys::PART_MAIN);
        assert!(part(&from, &to, keys::ELEMENT_KEY_FIXED_LEN).is_none());
        let mut overlay = scope.leave();

        let (all_from, all_to) = keys::collection_range(7);
        overlay.apply(Op::DeleteRange(&all_from, &all_to));
        let (from, to) = keys::part_range(7, keys::PART_MAIN);
        let scope = Scope::enter(overlay);
        let view = part(&from, &to, keys::ELEMENT_KEY_FIXED_LEN).unwrap();
        assert!(view.entries.is_empty() && view.removed);
        drop(scope);
    }
}

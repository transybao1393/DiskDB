//! Compacting the key range of one collection whose scans step over many
//! removed element records.
//!
//! Removing an element record (`HDEL`, `SREM`, `ZREM`, a `ZADD` that changes
//! a score) leaves a tombstone in RocksDB. A scan of the collection steps
//! over every tombstone in its way until a compaction has carried the
//! tombstone to the bottom of the tree, and nothing in RocksDB starts that
//! compaction for the sake of one small key range. This module does, off
//! the command path:
//!
//! - **A scan that finds them asks.** Every [`PartScan`] the engine makes
//!   counts the tombstones it stepped over (RocksDB's per-thread perf
//!   counter `internal_delete_skipped_count`, switched on for the life of
//!   the scan only). A scan that stepped over the limit, and over the
//!   limit again for every [`STEPS_PER_LIMIT`] steps it took, asks for a
//!   compaction of its collection when it is dropped. At the default limit
//!   of 2,000 that is 2,000 tombstones more than the scan took steps; at a
//!   limit of 1 it is any tombstone in a scan of fewer than 2,000 steps.
//! - **A collection nobody scans is looked at.** The write path counts the
//!   element records each command removes, per collection. After eight
//!   times the limit the worker thread scans the collection itself, as a
//!   reader of the whole of each part would, and applies the same rule.
//!   Lists are not counted: their scans start at the head position the
//!   header holds and never cross what was popped.
//!
//! One worker thread per engine runs the requests one at a time:
//! `compact_range` over `[00 01 cid, 00 01 cid+1)`, which flushes the
//! memtable if it holds keys of the range and compacts the files that
//! overlap the range down to the bottom level. After each compaction it
//! rests for a multiple of the time the compaction took
//! (`EngineTuning::churn_compaction_rest`, 19 by default), so it compacts
//! for at most a twentieth of the time whatever the commands do. A compaction is logically a no-op: it races with
//! nothing, and a collection that is removed meanwhile is simply not there
//! any more.
//!
//! Nothing here is stored. After a restart the counts of the write path
//! start at zero, and scans find what is left as before.

use super::elements::PartScan;
use super::keys;
use rocksdb::perf::{set_perf_stats, PerfContext, PerfMetric, PerfStatsLevel};
use rocksdb::{BottommostLevelCompaction, CompactOptions, DB};
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// A scan may step over the limit once, and once more for every this many
/// steps it takes, before it asks for a compaction. Tombstones cost a scan
/// about as much as records do, and a compaction costs more the larger the
/// collection is: a scan that read a million records is not helped by the
/// removal of a few thousand tombstones.
pub(crate) const STEPS_PER_LIMIT: u64 = 2000;

/// The worker looks at a collection once this many times the limit of its
/// element records have been removed since it last looked.
pub(crate) const UNREAD_FACTOR: u64 = 8;

/// Collections whose removals are counted at one time. When the table is
/// full the half with the fewest removals is forgotten.
const COUNTED_COLLECTIONS: usize = 4096;

/// Requests that may wait for the worker. One more is dropped; whatever
/// made it will make it again.
const WAITING_REQUESTS: usize = 256;

/// The parts a collection of this format can have.
const PARTS: [u8; 2] = [keys::PART_MAIN, keys::PART_SCORE_INDEX];

/// How often a look at a collection checks whether the engine is closing.
const STOP_CHECK_INTERVAL: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Job {
    /// A scan stepped over the tombstones: compact.
    Compact,
    /// Many removals and no scan: look first.
    Look,
}

/// Removals of element records from one collection, as counted by the
/// write path.
struct Removed {
    /// Since the worker was last asked to look, or since the last
    /// compaction.
    count: u64,
    /// The count at which the worker is asked to look.
    look_at: u64,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<(u64, Job)>,
    /// Collections that are waiting or being worked on.
    known: HashSet<u64>,
    /// The worker has taken a request and has not finished it.
    busy: bool,
    /// The worker is inside `compact_range`, or about to be.
    compacting: bool,
    stop: bool,
}

struct Shared {
    limit: u64,
    /// After a compaction that took `t` the worker starts no other for
    /// `rest * t`. A compaction rewrites whole table files, level 1 among
    /// them once the memtable has been flushed over it, so its cost has
    /// little to do with the size of the collection it is for; the rest is
    /// what keeps that cost in proportion when one collection is changed
    /// and scanned without end.
    rest: u32,
    removed: Mutex<HashMap<u64, Removed>>,
    queue: Mutex<Queue>,
    /// Signalled when a request arrives or the engine closes.
    wake: Condvar,
    /// Signalled when the worker has nothing left to do.
    idle: Condvar,
    /// Set with `Queue::stop`, for the worker to read without the lock.
    stopping: AtomicBool,
    requests: AtomicU64,
    looks: AtomicU64,
    compactions: AtomicU64,
}

/// What the churn control of an engine has done since it was opened.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChurnCounts {
    pub(crate) requests: u64,
    pub(crate) looks: u64,
    pub(crate) compactions: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing that holds these locks can leave the data half-changed.
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    /// Queue `job` for collection `cid` unless one is queued or running.
    fn request(&self, cid: u64, job: Job) {
        let mut queue = lock(&self.queue);
        if queue.stop || queue.waiting.len() >= WAITING_REQUESTS || !queue.known.insert(cid) {
            return;
        }
        queue.waiting.push_back((cid, job));
        self.requests.fetch_add(1, Ordering::Relaxed);
        drop(queue);
        self.wake.notify_all();
    }

    /// The fewest tombstones for which a reader that took `steps` steps
    /// asks for a compaction: `limit * (1 + steps / STEPS_PER_LIMIT)`,
    /// rounded down.
    fn tolerated(&self, steps: u64) -> u64 {
        let scaled = u128::from(self.limit) * (u128::from(STEPS_PER_LIMIT) + u128::from(steps));
        u64::try_from(scaled / u128::from(STEPS_PER_LIMIT)).unwrap_or(u64::MAX)
    }

    /// The rule, for a reader that took `steps` steps and stepped over
    /// `tombstones` tombstones on the way.
    fn worth_compacting(&self, tombstones: u64, steps: u64) -> bool {
        tombstones >= self.tolerated(steps)
    }
}

// ---------------------------------------------------------------------------
// The scans of commands
// ---------------------------------------------------------------------------

struct ThreadCounters {
    context: PerfContext,
    /// Watched scans alive on this thread.
    watching: Cell<u32>,
}

thread_local! {
    static COUNTERS: ThreadCounters = ThreadCounters { context: PerfContext::default(), watching: Cell::new(0) };
}

/// Tombstones the iterators of this thread have stepped over while
/// counting was on.
fn tombstones_skipped(counters: &ThreadCounters) -> u64 {
    counters.context.metric(PerfMetric::InternalDeleteSkippedCount)
}

/// Counts the tombstones a [`PartScan`] steps over, from its creation to
/// its drop, and asks for a compaction if they were too many.
///
/// RocksDB counts per thread, so a watch must end on the thread it began
/// on, and it is not `Send`. The engine's scans never leave their thread: a
/// command reads and decides without awaiting.
pub(crate) struct ScanWatch {
    shared: Arc<Shared>,
    cid: u64,
    /// The thread's counter when the scan was made; `None` if the thread's
    /// counters are gone (the thread is ending).
    before: Option<u64>,
    /// Keeps the watch, and the scan that holds it, on one thread.
    _one_thread: std::marker::PhantomData<*const ()>,
}

impl ScanWatch {
    fn begin(shared: Arc<Shared>, cid: u64) -> ScanWatch {
        let before = COUNTERS
            .try_with(|counters| {
                if counters.watching.get() == 0 {
                    set_perf_stats(PerfStatsLevel::EnableCount);
                }
                counters.watching.set(counters.watching.get() + 1);
                tombstones_skipped(counters)
            })
            .ok();
        ScanWatch { shared, cid, before, _one_thread: std::marker::PhantomData }
    }

    /// The scan is over after `steps` steps.
    pub(crate) fn end(&self, steps: u64) {
        let Some(before) = self.before else {
            return;
        };
        let skipped = COUNTERS
            .try_with(|counters| {
                let skipped = tombstones_skipped(counters).saturating_sub(before);
                let watching = counters.watching.get().saturating_sub(1);
                counters.watching.set(watching);
                if watching == 0 {
                    set_perf_stats(PerfStatsLevel::Disable);
                }
                skipped
            })
            .unwrap_or(0);
        if self.shared.worth_compacting(skipped, steps) {
            self.shared.request(self.cid, Job::Compact);
        }
    }
}

// ---------------------------------------------------------------------------
// The control
// ---------------------------------------------------------------------------

/// The churn control of one engine: the counts of the write path, the
/// queue, and the worker thread.
pub(crate) struct Churn {
    shared: Arc<Shared>,
    db: Arc<DB>,
    worker: Option<JoinHandle<()>>,
}

impl Churn {
    /// Start the worker. `limit` is at least 1.
    pub(crate) fn start(db: Arc<DB>, limit: u32, rest: u32) -> std::io::Result<Churn> {
        let shared = Arc::new(Shared {
            limit: u64::from(limit.max(1)),
            rest,
            removed: Mutex::new(HashMap::new()),
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            idle: Condvar::new(),
            stopping: AtomicBool::new(false),
            requests: AtomicU64::new(0),
            looks: AtomicU64::new(0),
            compactions: AtomicU64::new(0),
        });
        let worker = {
            let shared = shared.clone();
            let db = db.clone();
            std::thread::Builder::new().name("diskdb-churn".to_string()).spawn(move || work(&db, &shared))?
        };
        Ok(Churn { shared, db, worker: Some(worker) })
    }

    /// A watch for a scan of collection `cid` that is about to be made on
    /// this thread.
    pub(crate) fn watch(&self, cid: u64) -> ScanWatch {
        ScanWatch::begin(self.shared.clone(), cid)
    }

    /// A command has removed `count` element records of collection `cid`.
    /// `gone` if it removed the last ones and the collection with them.
    pub(crate) fn removed(&self, cid: u64, count: u64, gone: bool) {
        let look = {
            let mut removed = lock(&self.shared.removed);
            if gone {
                removed.remove(&cid);
                return;
            }
            if removed.len() >= COUNTED_COLLECTIONS && !removed.contains_key(&cid) {
                forget_the_quiet_half(&mut removed);
            }
            let first_look = self.shared.limit.saturating_mul(UNREAD_FACTOR);
            let entry = removed.entry(cid).or_insert(Removed { count: 0, look_at: first_look });
            entry.count = entry.count.saturating_add(count);
            if entry.count >= entry.look_at {
                entry.count = 0;
                true
            } else {
                false
            }
        };
        if look {
            self.shared.request(cid, Job::Look);
        }
    }

    pub(crate) fn counts(&self) -> ChurnCounts {
        ChurnCounts {
            requests: self.shared.requests.load(Ordering::Relaxed),
            looks: self.shared.looks.load(Ordering::Relaxed),
            compactions: self.shared.compactions.load(Ordering::Relaxed),
        }
    }

    /// Wait until the worker has finished every request made so far, for
    /// at most `at_most`. True if it has.
    pub(crate) fn wait_until_idle(&self, at_most: Duration) -> bool {
        let deadline = Instant::now() + at_most;
        let mut queue = lock(&self.shared.queue);
        while queue.busy || !queue.waiting.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            queue = self
                .shared
                .idle
                .wait_timeout(queue, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        true
    }
}

impl Drop for Churn {
    fn drop(&mut self) {
        // The worker holds a reference to the database, so it is joined
        // here: nothing of the engine may keep the database open once the
        // engine is gone. It gives up waiting, resting or looking at once.
        // A compaction it is in the middle of is told to stop the only way
        // this version of the bindings has: by telling RocksDB that the
        // database is closing, which is what the drop of the engine's
        // storage is about to do anyway. The compaction then ends with
        // nothing changed.
        let compacting = {
            let mut queue = lock(&self.shared.queue);
            queue.stop = true;
            queue.waiting.clear();
            self.shared.stopping.store(true, Ordering::SeqCst);
            queue.compacting
        };
        self.shared.wake.notify_all();
        self.shared.idle.notify_all();
        if compacting {
            self.db.cancel_all_background_work(false);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Make room in the table of counts: keep the half with the most removals.
fn forget_the_quiet_half(removed: &mut HashMap<u64, Removed>) {
    let mut counts: Vec<u64> = removed.values().map(|entry| entry.count).collect();
    let middle = counts.len() / 2;
    let (_, median, _) = counts.select_nth_unstable(middle);
    let median = *median;
    removed.retain(|_, entry| entry.count > median);
}

// ---------------------------------------------------------------------------
// The worker
// ---------------------------------------------------------------------------

fn work(db: &DB, shared: &Shared) {
    // This thread's own scans count for as long as it lives.
    set_perf_stats(PerfStatsLevel::EnableCount);
    let context = PerfContext::default();
    let mut rest = Duration::ZERO;
    loop {
        // Rest, then wait for a request. Only closing ends either early.
        let rested = Instant::now();
        let (cid, job) = {
            let mut queue = lock(&shared.queue);
            loop {
                if queue.stop {
                    return;
                }
                let resting = rest.saturating_sub(rested.elapsed());
                if !resting.is_zero() && !queue.waiting.is_empty() {
                    queue = shared.wake.wait_timeout(queue, resting).unwrap_or_else(|poisoned| poisoned.into_inner()).0;
                    continue;
                }
                if let Some(request) = queue.waiting.pop_front() {
                    queue.busy = true;
                    break request;
                }
                shared.idle.notify_all();
                queue = shared.wake.wait(queue).unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };

        let verdict = match job {
            Job::Compact => still_there(db, cid).then_some(Verdict::Compact),
            Job::Look => {
                shared.looks.fetch_add(1, Ordering::Relaxed);
                look(db, shared, &context, cid)
            }
        };

        rest = Duration::ZERO;
        match verdict {
            Some(Verdict::Compact) => {
                // Not after the engine began to close: `Churn::drop` reads
                // `compacting` under the same lock that sets `stop`.
                let go = {
                    let mut queue = lock(&shared.queue);
                    queue.compacting = !queue.stop;
                    queue.compacting
                };
                if go {
                    let started = Instant::now();
                    compact(db, cid);
                    rest = started.elapsed().saturating_mul(shared.rest);
                    lock(&shared.queue).compacting = false;
                    if !shared.stopping.load(Ordering::SeqCst) {
                        shared.compactions.fetch_add(1, Ordering::Relaxed);
                        // What a look found before no longer holds. The
                        // count stays: removals made while the compaction
                        // ran are in it, and counting too many only brings
                        // the next look forward.
                        if let Some(entry) = lock(&shared.removed).get_mut(&cid) {
                            entry.look_at = shared.limit.saturating_mul(UNREAD_FACTOR);
                        }
                    }
                }
            }
            Some(Verdict::LookAgainAfter(removals)) => {
                if let Some(entry) = lock(&shared.removed).get_mut(&cid) {
                    entry.look_at = removals;
                }
            }
            None => {
                lock(&shared.removed).remove(&cid);
            }
        }

        let mut queue = lock(&shared.queue);
        queue.busy = false;
        queue.known.remove(&cid);
    }
}

enum Verdict {
    Compact,
    /// Not worth it now; it cannot be before this many more removals.
    LookAgainAfter(u64),
}

/// True if any element record of the collection exists.
fn still_there(db: &DB, cid: u64) -> bool {
    PARTS.iter().any(|&part| {
        let mut scan = PartScan::unobserved(db, cid, part);
        scan.first();
        matches!(scan.current(), Ok(Some(_)))
    })
}

/// Scan every part of the collection as a reader of the whole part would
/// and apply the rule. `None` if the collection is gone, the scan failed or
/// the engine is closing.
fn look(db: &DB, shared: &Shared, context: &PerfContext, cid: u64) -> Option<Verdict> {
    let mut any = false;
    let mut compact = false;
    // The fewest removals after which some part could fall under the rule.
    let mut soonest = u64::MAX;
    for part in PARTS {
        let before = context.metric(PerfMetric::InternalDeleteSkippedCount);
        let mut records = 0u64;
        let mut scan = PartScan::unobserved(db, cid, part);
        scan.first();
        loop {
            match scan.current() {
                Ok(Some(_)) => records += 1,
                Ok(None) => break,
                Err(error) => {
                    log::warn!("Could not read collection {} to see whether it needs compacting: {}", cid, error);
                    return None;
                }
            }
            if records % STOP_CHECK_INTERVAL == 0 && shared.stopping.load(Ordering::Relaxed) {
                return None;
            }
            scan.next();
        }
        let tombstones = context.metric(PerfMetric::InternalDeleteSkippedCount).saturating_sub(before);
        any |= records > 0;
        // A reader of the whole part takes one step per record and one to
        // find the end.
        compact |= shared.worth_compacting(tombstones, records + 1);
        soonest = soonest.min(shared.tolerated(records + 1).saturating_sub(tombstones));
    }
    if !any {
        return None;
    }
    if compact {
        return Some(Verdict::Compact);
    }
    Some(Verdict::LookAgainAfter(soonest.max(shared.limit.saturating_mul(UNREAD_FACTOR))))
}

/// Compact the key range of one collection down to the bottom level and
/// wait for it.
fn compact(db: &DB, cid: u64) {
    let (from, to) = keys::collection_range(cid);
    let mut options = CompactOptions::default();
    // Other compactions go on beside this one.
    options.set_exclusive_manual_compaction(false);
    // A file that was moved to the bottom level without being rewritten
    // still holds its tombstones, and so does one that was written while a
    // snapshot needed them. Files this compaction itself wrote there are
    // not rewritten twice.
    options.set_bottommost_level_compaction(BottommostLevelCompaction::ForceOptimized);
    db.compact_range_opt(Some(&from[..]), Some(&to[..]), &options);
}

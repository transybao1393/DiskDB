//! Storage format 2, the format a new database is created in.
//!
//! The layout is stable: a database written by this build stays readable
//! and writable by later ones, and the bytes of every kind of record are
//! pinned by `the_format_2_layout_is_frozen` in `tests/v2_format_test.rs`.
//! A change to them needs a new format version and a migration, not an
//! edit here.
//!
//! Every user key has one RocksDB entry, as in format 1, but its value is a
//! [header record](header) with a hand-written binary layout instead of
//! bincode: strings and JSON as raw bytes, collections [inline](inline) with
//! their entries in a defined order.
//!
//! A collection that outgrows the inline thresholds ([`V2Options`]) is
//! stored *per element*: the header keeps a [collection ID](cid) and a
//! count, and every member or field is a record of its own under
//! [`00 01, collection ID`](keys), so that adding, removing or reading one
//! element costs the same whatever the size of the collection. Every
//! collection type has this encoding. A per-element collection
//! never goes back to inline: one that loses its last element is deleted,
//! and the next write to the key starts a new inline collection.
//!
//! [`V2Engine`] runs every command directly on these records. A command
//! reads the header of each key it names once, decides its reply and its
//! changes from that, and applies the changes as one `WriteBatch`
//! ([`changes`]) through the storage's write path, so the sync mode applies
//! to it as to format 1, and a header never disagrees with its elements
//! after a crash. Write commands run under the executor's per-key locks;
//! read commands take none.
//!
//! # Adding the per-element encoding of another type
//!
//! Everything a type needs is here already; none of it has to change:
//!
//! - [`State::stored`] and [`State::stored_for_write`] return [`Stored`]:
//!   the inline body, or the decoded per-element body
//!   ([`header::ListBody`], [`header::CountedBody`], [`header::StreamBody`]).
//!   The type's commands call these instead of [`State::typed`], which
//!   refuses a per-element value.
//! - [`V2Engine::fits_inline`] applies the thresholds;
//!   [`V2Engine::new_collection`] allocates the collection ID and adds the
//!   directory record; [`changes::Changes`] builds the batch, including the
//!   teardown of whatever the command replaces.
//! - [`V2Engine::element`] reads one element; [`elements::PartScan`] walks a
//!   part of a collection, on the database or on a snapshot.
//! - `DEL`, `SET`, expiry and `Storage::set` already tear down a
//!   per-element collection of any type, by its collection ID alone.
//!
//! What the type itself adds: its commands, in its own file; its arm in
//! [`V2Engine::whole_value`] and in `store_whole_value` (this file); and its
//! [`check::ElementChecker`], named in [`check::checker_for`].
//!
//! # Expiry
//!
//! A header may carry an absolute expiry time. No command of this build sets
//! one, but all of them honour one written by a later version: an expired
//! value is absent to every command, a write command that finds one removes
//! or replaces it, and a write to a live value keeps its expiry (`SET`
//! clears it).

pub mod check;
pub mod cid;
pub mod codec;
pub mod elements;
pub mod header;
pub mod inline;
pub mod keys;

mod changes;
mod churn;
mod generic;
mod hash;
mod json;
mod list;
mod scan;
mod set;
mod stream;
mod string;
mod zset;

use crate::clock::{Clock, SystemClock};
use crate::data_types::{DataType, WRONGTYPE};
use crate::error::{DiskDBError, Result};
use crate::protocol::{Request, Response};
use crate::storage::rocksdb_storage::WritePath;
use changes::{Changes, Effects, Leftover};
use churn::Churn;
use cid::CidAllocator;
use elements::{PartScan, SeekMode};
use header::{begin_record, CountedBody, Encoding, Header, ListBody, PerElementBody, StreamBody, ValueType};
use keys::KeyClass;
use rocksdb::{DBPinnableSlice, ReadOptions, Snapshot, WriteBatch, DB};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// The default of [`V2Options::inline_max_entries`].
pub const DEFAULT_INLINE_MAX_ENTRIES: usize = 128;
/// The default of [`V2Options::inline_max_bytes`].
pub const DEFAULT_INLINE_MAX_BYTES: usize = 4096;

/// What a format-2 writer may be told. None of it is part of the format:
/// a database written with one setting is read and written with any other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2Options {
    /// A collection with more entries than this is stored per element.
    pub inline_max_entries: usize,
    /// A collection whose whole inline header record would be longer than
    /// this many bytes is stored per element.
    pub inline_max_bytes: usize,
}

impl Default for V2Options {
    fn default() -> Self {
        V2Options { inline_max_entries: DEFAULT_INLINE_MAX_ENTRIES, inline_max_bytes: DEFAULT_INLINE_MAX_BYTES }
    }
}

/// How a format-2 engine reads and writes, apart from what it stores.
/// Settings of one open database: nothing here is part of the format, and
/// a database behaves the same with any of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EngineTuning {
    /// How scans inside a collection seek. [`SeekMode::Prefix`] only for a
    /// database that is open with the format-2 prefix extractor.
    pub seek_mode: SeekMode,
    /// `SET` writes without reading the header it replaces when the key
    /// certainly has no directory record (see `string.rs`).
    pub blind_set: bool,
    /// Ask RocksDB to flush the memtable once this many collections have
    /// been torn down since the engine last asked; 0 never asks. Each
    /// teardown is a range tombstone, and the first read after a range
    /// tombstone is written sorts every range tombstone of the memtable
    /// again.
    pub teardown_flush_limit: u32,
    /// Compact the key range of a collection, in the background, when a
    /// scan of it stepped over this many removed element records, and
    /// over as many again for every 2,000 steps it took; 0 never does.
    /// See [`churn`].
    pub churn_compaction_limit: u32,
    /// After such a compaction the background thread starts no other for
    /// this many times as long as the compaction took.
    pub churn_compaction_rest: u32,
}

/// What a format-2 engine has done to per-element collections since it was
/// opened. For tests and diagnostics; nothing is stored.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EngineCounters {
    /// Inline (or new) collections stored per element: collection IDs put to
    /// use.
    pub conversions: u64,
    /// Per-element collections deleted because a command removed their last
    /// element. The key's next collection starts inline again.
    pub emptied: u64,
    /// Per-element collections removed whole, with a range delete: by `DEL`,
    /// by `SET` or `Storage::set` over them, or because they had expired.
    pub teardowns: u64,
    /// `SET` commands that wrote without reading the old header.
    pub blind_sets: u64,
    /// Memtable flushes asked for because of
    /// [`EngineTuning::teardown_flush_limit`].
    pub teardown_flushes: u64,
    /// Compactions of one collection's key range asked for because of
    /// [`EngineTuning::churn_compaction_limit`]: by a scan that stepped
    /// over too many removed records, or as a look at a collection that
    /// lost many records and was not scanned. A request for a collection
    /// that already has one waiting or running is not counted.
    pub churn_requests: u64,
    /// The looks among them that the background thread has begun.
    pub churn_looks: u64,
    /// Compactions of one collection's key range that the background
    /// thread has finished.
    pub churn_compactions: u64,
}

#[derive(Default)]
struct Counters {
    conversions: AtomicU64,
    emptied: AtomicU64,
    teardowns: AtomicU64,
    blind_sets: AtomicU64,
    /// Teardowns since the engine last asked for a flush.
    unflushed_teardowns: AtomicU64,
    teardown_flushes: AtomicU64,
}

/// Runs commands on a format-2 database.
pub struct V2Engine {
    db: Arc<DB>,
    writer: WritePath,
    options: V2Options,
    tuning: EngineTuning,
    cids: CidAllocator,
    counters: Counters,
    /// `None` when [`EngineTuning::churn_compaction_limit`] is 0.
    churn: Option<Churn>,
}

/// What a command decided: its reply, and the changes to apply first.
pub(crate) struct Outcome {
    pub(crate) reply: Response,
    pub(crate) batch: Option<WriteBatch>,
    /// What `batch` does to per-element collections.
    pub(crate) effects: Effects,
}

impl Outcome {
    /// A reply with nothing to write.
    pub(crate) fn reply(reply: Response) -> Outcome {
        Outcome { reply, batch: None, effects: Effects::default() }
    }
}

/// What a write command does to its key.
pub(crate) enum Change {
    /// Leave the key as it is.
    None,
    /// Store this header record.
    Put(Vec<u8>),
    /// Remove the key.
    Delete,
}

/// What lies at a key, as a command must see it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum State<'a> {
    /// Nothing is stored.
    Absent,
    /// A value whose expiry time has passed. Commands treat the key as
    /// absent; write commands also remove or replace the record.
    Expired(Header<'a>),
    Live(Header<'a>),
}

/// A live raw or inline value of the type a command asked for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Existing<'a> {
    pub(crate) body: &'a [u8],
    pub(crate) expiry_ms: Option<u64>,
    pub(crate) freeform: bool,
}

/// A live collection of the type a command asked for, in either encoding.
/// `B` is the per-element body of the type: [`CountedBody`], [`ListBody`]
/// or [`StreamBody`].
#[derive(Debug, Clone, Copy)]
pub(crate) enum Stored<'a, B> {
    /// The whole collection is in the header.
    Inline(Existing<'a>),
    /// The elements are records of their own under `body`'s collection ID.
    PerElement { body: B, expiry_ms: Option<u64> },
}

/// The per-element body of one kind of collection, picked out of a decoded
/// [`PerElementBody`].
pub(crate) trait TypedBody: Sized {
    fn of(body: PerElementBody) -> Option<Self>;
}

impl TypedBody for CountedBody {
    fn of(body: PerElementBody) -> Option<Self> {
        match body {
            PerElementBody::Counted(body) => Some(body),
            _ => None,
        }
    }
}

impl TypedBody for ListBody {
    fn of(body: PerElementBody) -> Option<Self> {
        match body {
            PerElementBody::List(body) => Some(body),
            _ => None,
        }
    }
}

impl TypedBody for StreamBody {
    fn of(body: PerElementBody) -> Option<Self> {
        match body {
            PerElementBody::Stream(body) => Some(body),
            _ => None,
        }
    }
}

/// What removing or replacing the value under `header` at `key` takes.
fn leftover_of(key: &str, header: &Header<'_>) -> Result<Leftover> {
    Ok(match header.per_element().map_err(|e| keys::corrupt(key, e))? {
        Some(body) => Leftover::PerElement(body.cid()),
        None => Leftover::Plain,
    })
}

impl<'a> State<'a> {
    /// Decode the record found at `key`, if any, and apply the expiry rule.
    pub(crate) fn of(key: &str, record: Option<&'a [u8]>, now_ms: u64) -> Result<State<'a>> {
        let Some(record) = record else {
            return Ok(State::Absent);
        };
        let header = Header::decode(record).map_err(|e| keys::corrupt(key, e))?;
        if header.is_expired(now_ms) {
            Ok(State::Expired(header))
        } else {
            Ok(State::Live(header))
        }
    }

    /// The type of the live value, if there is one.
    pub(crate) fn live_type(&self) -> Option<ValueType> {
        match self {
            State::Live(header) => Some(header.value_type),
            State::Absent | State::Expired(_) => None,
        }
    }

    /// For a read command on a value of type `wanted` that this build keeps
    /// raw or inline only: the live value, or `None` if the key is absent or
    /// expired. A live value of another type is the `WRONGTYPE` error, and
    /// one stored per element is refused.
    pub(crate) fn typed(&self, key: &str, wanted: ValueType) -> Result<Option<Existing<'a>>> {
        match self {
            State::Absent | State::Expired(_) => Ok(None),
            State::Live(header) if header.value_type != wanted => Err(wrong_type()),
            State::Live(header) => {
                supported(key, header)?;
                Ok(Some(Existing { body: header.body, expiry_ms: header.expiry_ms, freeform: header.freeform }))
            }
        }
    }

    /// For a write command: [`State::typed`], and the expired record that
    /// lies at the key, if any, which the command has to remove or replace.
    pub(crate) fn typed_for_write(&self, key: &str, wanted: ValueType) -> Result<(Option<Existing<'a>>, Leftover)> {
        Ok((self.typed(key, wanted)?, self.stale(key)?))
    }

    /// For a read command on a collection of type `wanted` that has a
    /// per-element encoding: the live collection in whichever encoding it is
    /// stored, or `None` if the key is absent or expired. A live value of
    /// another type is the `WRONGTYPE` error.
    pub(crate) fn stored<B: TypedBody>(&self, key: &str, wanted: ValueType) -> Result<Option<Stored<'a, B>>> {
        match self {
            State::Absent | State::Expired(_) => Ok(None),
            State::Live(header) if header.value_type != wanted => Err(wrong_type()),
            State::Live(header) => match header.per_element().map_err(|e| keys::corrupt(key, e))? {
                None => Ok(Some(Stored::Inline(Existing {
                    body: header.body,
                    expiry_ms: header.expiry_ms,
                    freeform: header.freeform,
                }))),
                Some(body) => match B::of(body) {
                    Some(body) => Ok(Some(Stored::PerElement { body, expiry_ms: header.expiry_ms })),
                    None => Err(keys::corrupt_content(key, "the per-element body is not the one its type has")),
                },
            },
        }
    }

    /// For a write command: [`State::stored`], and the expired record that
    /// lies at the key, if any.
    pub(crate) fn stored_for_write<B: TypedBody>(
        &self,
        key: &str,
        wanted: ValueType,
    ) -> Result<(Option<Stored<'a, B>>, Leftover)> {
        Ok((self.stored(key, wanted)?, self.stale(key)?))
    }

    /// The expired record at the key, if there is one: what a write command
    /// that starts from nothing has to remove or replace.
    pub(crate) fn stale(&self, key: &str) -> Result<Leftover> {
        match self {
            State::Expired(header) => leftover_of(key, header),
            State::Absent | State::Live(_) => Ok(Leftover::None),
        }
    }

    /// The record at the key, live or expired: what a command that replaces
    /// the value whatever it is (`SET`, `DEL`) has to remove.
    pub(crate) fn replaced(&self, key: &str) -> Result<Leftover> {
        match self {
            State::Live(header) | State::Expired(header) => leftover_of(key, header),
            State::Absent => Ok(Leftover::None),
        }
    }
}

/// Refuse a value in the per-element encoding. Used for the types whose
/// per-element encoding this build does not have.
pub(crate) fn supported(key: &str, header: &Header<'_>) -> Result<()> {
    match header.encoding {
        Encoding::Raw | Encoding::Inline => Ok(()),
        Encoding::PerElement => Err(keys::per_element_unsupported(key)),
    }
}

/// Stored bytes as the text a reply carries. Commands only ever store
/// UTF-8, so anything else is corruption.
pub(crate) fn text(key: &str, bytes: &[u8]) -> Result<String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(text.to_string()),
        Err(_) => Err(keys::corrupt_content(key, "stored text is not valid UTF-8")),
    }
}

pub(crate) fn bulk(key: &str, bytes: &[u8]) -> Result<Response> {
    Ok(Response::String(Some(text(key, bytes)?)))
}

pub(crate) fn wrong_type() -> DiskDBError {
    DiskDBError::Command(WRONGTYPE.to_string())
}

/// The outcome of a write command whose only record is the header at `key`.
/// An expired record that the command does not replace is removed, and an
/// expired per-element collection is torn down in the same batch either way.
///
/// A command that writes element records builds its batch with
/// [`Changes`], starting from [`Changes::replacing`].
pub(crate) fn write_outcome(key: &str, stale: Leftover, reply: Response, change: Change) -> Outcome {
    let mut changes = Changes::replacing(key, stale);
    match change {
        Change::Put(record) => changes.put_header(key, &record),
        Change::Delete => changes.delete_header(key),
        Change::None if stale != Leftover::None => changes.delete_header(key),
        Change::None => {}
    }
    changes.into_outcome(reply)
}

/// Finish the removals that graveyard records ask for: for each record
/// `00 03 cid`, delete the element records of `cid` and the graveyard record
/// in one batch. No writer of this build creates graveyard records; every
/// format-2 build drains them at open, so that a later build may use them.
fn drain_graveyard(db: &DB) -> Result<()> {
    let mut options = ReadOptions::default();
    options.set_iterate_lower_bound(keys::GRAVEYARD_PREFIX.to_vec());
    options.set_iterate_upper_bound(keys::GRAVEYARD_END.to_vec());
    // The scan crosses collection IDs.
    options.set_total_order_seek(true);
    let mut pending = Vec::new();
    {
        let mut iterator = db.raw_iterator_opt(options);
        iterator.seek(keys::GRAVEYARD_PREFIX);
        while let Some(key) = iterator.key() {
            match keys::classify(key) {
                KeyClass::Graveyard { cid } => pending.push(cid),
                // Not a record this build understands: the consistency
                // checker reports it; nothing is removed on a guess.
                _ => log::warn!("Ignoring an unrecognized graveyard record {:02x?}", key),
            }
            iterator.next();
        }
        iterator.status()?;
    }
    for cid in pending {
        let mut batch = WriteBatch::default();
        let (from, to) = keys::collection_range(cid);
        batch.delete_range(from, to);
        batch.delete(keys::graveyard_key(cid));
        db.write(batch)?;
        log::info!("Removed the leftover elements of collection {}", cid);
    }
    Ok(())
}

/// Redis-style inclusive `start..=stop` indexes as a range safe to slice with.
pub(crate) fn resolve_range(start: i64, stop: i64, len: usize) -> std::ops::Range<usize> {
    crate::data_types::resolve_range(start, stop, len)
}

impl V2Engine {
    /// The engine of an open format-2 database. Reads the collection ID
    /// high-water mark and finishes any removal a graveyard record asks for.
    pub(crate) fn open(
        db: Arc<DB>,
        writer: WritePath,
        options: V2Options,
        tuning: EngineTuning,
    ) -> Result<V2Engine> {
        drain_graveyard(&db)?;
        let cids = CidAllocator::open(db.clone())?;
        let churn = match tuning.churn_compaction_limit {
            0 => None,
            limit => Some(Churn::start(db.clone(), limit, tuning.churn_compaction_rest)?),
        };
        Ok(V2Engine { db, writer, options, tuning, cids, counters: Counters::default(), churn })
    }

    /// What this engine has done to per-element collections since it was
    /// opened.
    pub(crate) fn counters(&self) -> EngineCounters {
        let churn = self.churn.as_ref().map(|churn| churn.counts()).unwrap_or_default();
        EngineCounters {
            conversions: self.counters.conversions.load(Ordering::Relaxed),
            emptied: self.counters.emptied.load(Ordering::Relaxed),
            teardowns: self.counters.teardowns.load(Ordering::Relaxed),
            blind_sets: self.counters.blind_sets.load(Ordering::Relaxed),
            teardown_flushes: self.counters.teardown_flushes.load(Ordering::Relaxed),
            churn_requests: churn.requests,
            churn_looks: churn.looks,
            churn_compactions: churn.compactions,
        }
    }

    /// Wait until the background thread has finished every compaction of a
    /// churned collection asked for so far, for at most `at_most`. True if
    /// it has, or if there is no such thread.
    pub(crate) fn wait_for_churn_compactions(&self, at_most: std::time::Duration) -> bool {
        self.churn.as_ref().map_or(true, |churn| churn.wait_until_idle(at_most))
    }

    /// Run the consistency checker on the database.
    pub(crate) fn check(&self) -> Result<check::CheckReport> {
        check::verify(&self.db)
    }

    /// Write a batch through the storage's write path and count what it did.
    async fn apply(&self, batch: WriteBatch, effects: Effects) -> Result<()> {
        self.writer.write(batch).await?;
        self.counters.conversions.fetch_add(effects.conversions, Ordering::Relaxed);
        self.counters.emptied.fetch_add(effects.emptied, Ordering::Relaxed);
        self.counters.teardowns.fetch_add(effects.teardowns, Ordering::Relaxed);
        let limit = u64::from(self.tuning.teardown_flush_limit);
        if effects.teardowns > 0 && limit > 0 {
            let unflushed = self.counters.unflushed_teardowns.fetch_add(effects.teardowns, Ordering::Relaxed);
            if unflushed + effects.teardowns >= limit {
                self.counters.unflushed_teardowns.store(0, Ordering::Relaxed);
                self.counters.teardown_flushes.fetch_add(1, Ordering::Relaxed);
                // Not waited for: the flush runs on RocksDB's background
                // threads. Nothing depends on it but read latency.
                let mut flush = rocksdb::FlushOptions::default();
                flush.set_wait(false);
                if let Err(error) = self.db.flush_opt(&flush) {
                    log::warn!("Could not start a flush after {} removed collections: {}", limit, error);
                }
            }
        }
        if effects.removed > 0 {
            if let Some(churn) = &self.churn {
                churn.removed(effects.removed_from, effects.removed, effects.emptied > 0);
            }
        }
        Ok(())
    }

    /// True if a collection of `entries` entries whose whole inline header
    /// record is `record_len` bytes long is to be stored inline. An empty
    /// collection always is: the per-element encoding has no empty form.
    pub(crate) fn fits_inline(&self, entries: usize, record_len: usize) -> bool {
        entries == 0 || (entries <= self.options.inline_max_entries && record_len <= self.options.inline_max_bytes)
    }

    /// Make the value at `key` a new per-element collection in `changes`:
    /// allocate its collection ID and add its directory record. The caller
    /// puts the header and every element into the same `changes`.
    ///
    /// The ID is reserved durably before it is returned (see [`cid`]). If
    /// the command then fails or the process dies, the ID is simply never
    /// used.
    pub(crate) fn new_collection(&self, changes: &mut Changes, key: &str) -> Result<u64> {
        let cid = self.cids.allocate()?;
        changes.begin_collection(key, cid);
        Ok(cid)
    }

    /// One element record of a collection, if it exists.
    pub(crate) fn element(&self, cid: u64, part: u8, suffix: &[u8]) -> Result<Option<DBPinnableSlice<'_>>> {
        Ok(self.db.get_pinned(keys::element_key(cid, part, suffix))?)
    }

    /// A cursor over one part of a collection, on the latest state.
    pub(crate) fn scan(&self, cid: u64, part: u8) -> PartScan<'_> {
        // The watch begins before the iterator is made, so that it sees
        // whatever making it steps over.
        let watch = self.churn.as_ref().map(|churn| churn.watch(cid));
        let scan = PartScan::with_mode(&self.db, cid, part, self.tuning.seek_mode);
        match watch {
            Some(watch) => scan.watched(watch),
            None => scan,
        }
    }

    /// A cursor over one part of a collection, on the state a snapshot of
    /// this engine's database holds.
    pub(crate) fn scan_in<'a>(&self, snapshot: &'a Snapshot<'a>, cid: u64, part: u8) -> PartScan<'a> {
        let watch = self.churn.as_ref().map(|churn| churn.watch(cid));
        let scan = PartScan::in_snapshot_with_mode(snapshot, cid, part, self.tuning.seek_mode);
        match watch {
            Some(watch) => scan.watched(watch),
            None => scan,
        }
    }

    /// The record stored at a user key. Refuses a reserved key.
    pub(crate) fn read(&self, key: &str) -> Result<Option<DBPinnableSlice<'_>>> {
        keys::check_user_key(key)?;
        Ok(self.db.get_pinned(key.as_bytes())?)
    }

    /// Run one request with `now_ms` as the current time. `BACKUP` is not
    /// handled here: it belongs to the storage that owns this engine.
    pub(crate) async fn execute(&self, request: Request, now_ms: u64) -> Result<Response> {
        // All reading and deciding is synchronous, so that no pinned slice
        // is held across the await of the write.
        let outcome = self.plan(request, now_ms)?;
        if let Some(batch) = outcome.batch {
            self.apply(batch, outcome.effects).await?;
        }
        Ok(outcome.reply)
    }

    fn plan(&self, request: Request, now: u64) -> Result<Outcome> {
        match request {
            Request::Get { key } => self.get(&key, now),
            Request::Set { key, value } => self.set(&key, &value, now),
            Request::SetWith { key, value, condition, get } => {
                self.set_with(&key, &value, condition, get, (Response::Ok, Response::Null), now)
            }
            Request::SetNx { key, value } => self.set_with(
                &key,
                &value,
                Some(crate::protocol::SetCondition::IfAbsent),
                false,
                (Response::Integer(1), Response::Integer(0)),
                now,
            ),
            Request::StrLen { key } => self.strlen(&key, now),
            Request::MGet { keys } => self.mget(&keys, now),
            Request::MSet { pairs } => self.mset(&pairs, now),
            Request::Incr { key } => self.incr_by(&key, 1, now),
            Request::Decr { key } => self.incr_by(&key, -1, now),
            Request::IncrBy { key, delta } => self.incr_by(&key, delta, now),
            Request::DecrBy { key, delta } => match delta.checked_neg() {
                Some(delta) => self.incr_by(&key, delta, now),
                None => Ok(Outcome::reply(Response::Error(string::OVERFLOW.to_string()))),
            },
            Request::Append { key, value } => self.append(&key, &value, now),

            Request::LPush { key, values } => self.push(&key, &values, list::End::Head, now),
            Request::RPush { key, values } => self.push(&key, &values, list::End::Tail, now),
            Request::LPop { key, count: None } => self.pop(&key, list::End::Head, now),
            Request::RPop { key, count: None } => self.pop(&key, list::End::Tail, now),
            Request::LPop { key, count: Some(count) } => self.pop_many(&key, list::End::Head, count, now),
            Request::RPop { key, count: Some(count) } => self.pop_many(&key, list::End::Tail, count, now),
            Request::LRange { key, start, stop } => self.lrange(&key, start, stop, now),
            Request::LLen { key } => self.llen(&key, now),

            Request::SAdd { key, members } => self.sadd(&key, &members, now),
            Request::SRem { key, members } => self.srem(&key, &members, now),
            Request::SMembers { key } => self.smembers(&key, now),
            Request::SIsMember { key, member } => self.sismember(&key, &member, now),
            Request::SCard { key } => self.scard(&key, now),

            Request::HSet { key, field, value } => self.hset(&key, &[(field, value)], now),
            Request::HSetMany { key, pairs } => self.hset(&key, &pairs, now),
            Request::HMGet { key, fields } => self.hmget(&key, &fields, now),
            Request::HLen { key } => self.hlen(&key, now),
            Request::HGet { key, field } => self.hget(&key, &field, now),
            Request::HDel { key, fields } => self.hdel(&key, &fields, now),
            Request::HGetAll { key } => self.hgetall(&key, now),
            Request::HExists { key, field } => self.hexists(&key, &field, now),

            Request::ZAdd { key, members } => self.zadd(&key, &members, now),
            Request::ZRem { key, members } => self.zrem(&key, &members, now),
            Request::ZRange { key, start, stop, with_scores } => self.zrange(&key, start, stop, with_scores, now),
            Request::ZScore { key, member } => self.zscore(&key, &member, now),
            Request::ZCard { key } => self.zcard(&key, now),

            Request::HScan { key, cursor, count } => self.scan_collection(&key, &cursor, count, ValueType::Hash, now),
            Request::SScan { key, cursor, count } => self.scan_collection(&key, &cursor, count, ValueType::Set, now),
            Request::ZScan { key, cursor, count } => self.scan_collection(&key, &cursor, count, ValueType::ZSet, now),

            Request::JsonSet { key, path, value } => self.json_set(&key, &path, &value, now),
            Request::JsonGet { key, path } => self.json_get(&key, &path, now),
            Request::JsonDel { key, path } => self.json_del(&key, &path, now),

            Request::XAdd { key, id, fields } => self.xadd(&key, &id, fields, now),
            Request::XRange { key, start, end, count } => self.xrange(&key, &start, &end, count, false, now),
            Request::XRangeEntries { key, start, end, count } => self.xrange(&key, &start, &end, count, true, now),
            Request::XLen { key } => self.xlen(&key, now),

            Request::Type { key } => self.type_of(&key, now),
            Request::Del { keys } => self.del(&keys, now),
            Request::Exists { keys } => self.exists(&keys, now),

            Request::Backup { .. } => {
                Err(DiskDBError::Database("BACKUP is run by the storage, not by its command engine".to_string()))
            }
            // Answered from what the executor counts and what the storage
            // reports, before a request reaches an engine.
            Request::Info | Request::InfoSection { .. } | Request::DbSize | Request::Slowlog { .. } => Err(
                DiskDBError::Database("INFO, DBSIZE and SLOWLOG are answered by the executor, not by an engine".to_string()),
            ),
            // Listed one by one so that a new request cannot fall through
            // to here unnoticed.
            request @ (Request::Ping
            | Request::Echo { .. }
            | Request::FlushDb
            | Request::Auth { .. }
            | Request::Quit
            | Request::Hello { .. }
            | Request::Select { .. }
            | Request::Client { .. }
            | Request::CommandInfo { .. }) => Ok(Outcome::reply(generic::keyless_reply(request))),
        }
    }
}

// ---------------------------------------------------------------------------
// The `Storage` methods on a format-2 database.
//
// Commands do not use these. They exist for callers that hold a `Storage`
// and read or write whole values. They take the time from the system clock.
// ---------------------------------------------------------------------------

impl V2Engine {
    fn system_now() -> u64 {
        SystemClock.now_ms()
    }

    /// `Storage::get`: the whole value at `key`.
    pub(crate) fn whole_value(&self, key: &str) -> Result<Option<DataType>> {
        let record = self.read(key)?;
        let header = match State::of(key, record.as_deref(), Self::system_now())? {
            State::Live(header) => header,
            State::Absent | State::Expired(_) => return Ok(None),
        };
        Ok(Some(match header.value_type {
            ValueType::String => DataType::String(text(key, header.body)?),
            ValueType::Json => {
                let value = serde_json::from_str(&text(key, header.body)?)
                    .map_err(|_| keys::corrupt_content(key, "stored JSON does not parse"))?;
                DataType::Json(value)
            }
            // Each collection type reads its own encodings, in its own file.
            ValueType::List => self.whole_list(key, &header)?,
            ValueType::Set => self.whole_set(key, &header)?,
            ValueType::Hash => self.whole_hash(key, &header)?,
            ValueType::ZSet => self.whole_zset(key, &header)?,
            ValueType::Stream => self.whole_stream(key, &header)?,
        }))
    }

    /// Add to `changes` the records of a whole value at `key`, with no
    /// expiry. `changes` already holds the removal of whatever it replaces.
    fn store_whole_value(&self, changes: &mut Changes, key: &str, value: &DataType) -> Result<()> {
        match value {
            DataType::String(text) => {
                let mut record = begin_record(ValueType::String, Encoding::Raw, false, None, text.len());
                record.extend_from_slice(text.as_bytes());
                changes.put_header(key, &record);
                Ok(())
            }
            DataType::Json(value) => {
                let text = value.to_string();
                let mut record = begin_record(ValueType::Json, Encoding::Raw, false, None, text.len());
                record.extend_from_slice(text.as_bytes());
                changes.put_header(key, &record);
                Ok(())
            }
            // Each collection type chooses its own encoding, in its own file.
            DataType::List(items) => self.store_whole_list(changes, key, items),
            DataType::Set(members) => self.store_whole_set(changes, key, members),
            DataType::Hash(hash) => self.store_whole_hash(changes, key, hash),
            DataType::SortedSet(zset) => self.store_whole_zset(changes, key, zset),
            DataType::Stream(entries) => self.store_whole_stream(changes, key, entries),
        }
    }

    /// `Storage::set`: replace whatever is at `key` with `value`, in one
    /// batch. A per-element collection that is replaced is torn down.
    pub(crate) async fn replace_whole_value(&self, key: &str, value: &DataType) -> Result<()> {
        let (batch, effects) = {
            let old = self.read(key)?;
            let replaced = State::of(key, old.as_deref(), Self::system_now())?.replaced(key)?;
            let mut changes = Changes::replacing(key, replaced);
            self.store_whole_value(&mut changes, key, value)?;
            changes.into_parts()
        };
        self.apply(batch, effects).await
    }

    /// `Storage::delete_multiple` (and `delete`): as `DEL`.
    pub(crate) async fn delete_keys(&self, keys: &[String]) -> Result<usize> {
        let outcome = self.del(keys, Self::system_now())?;
        let deleted = match outcome.reply {
            Response::Integer(deleted) => deleted as usize,
            _ => 0,
        };
        if let Some(batch) = outcome.batch {
            self.apply(batch, outcome.effects).await?;
        }
        Ok(deleted)
    }

    /// `Storage::exists_multiple` (and `exists`): as `EXISTS`.
    pub(crate) fn count_existing(&self, keys: &[String]) -> Result<usize> {
        match self.exists(keys, Self::system_now())?.reply {
            Response::Integer(count) => Ok(count as usize),
            _ => Ok(0),
        }
    }

    /// `Storage::get_type`: as `TYPE`, with `None` for a missing key.
    pub(crate) fn type_name(&self, key: &str) -> Result<Option<String>> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), Self::system_now())?;
        Ok(state.live_type().map(|value_type| value_type.name().to_string()))
    }
}

#[cfg(test)]
mod batch_tests;

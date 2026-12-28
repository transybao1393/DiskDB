use crate::data_types::DataType;
use crate::error::{DiskDBError, Result};
use crate::protocol::{Request, Response};
use crate::storage::engine::{CommandEngine, EngineContext, EngineTransaction, ExpiredScan};
use crate::storage::format::{
    self, FormatMarker, DEFAULT_NEW_FORMAT_VERSION, FORMAT_MARKER_KEY, MAX_SUPPORTED_FORMAT_VERSION,
};
use crate::storage::v2::check::CheckReport;
use crate::storage::v2::elements::SeekMode;
use crate::storage::v2::keys;
use crate::storage::v2::{
    EngineCounters, EngineTuning, V2Engine, V2Options, DEFAULT_INLINE_MAX_BYTES, DEFAULT_INLINE_MAX_ENTRIES,
};
use crate::clock::{Clock, SystemClock};
use crate::storage::{BackupStats, Storage, StorageGauge, StorageStats, WalSyncStats};
use async_trait::async_trait;
use crate::config::{Config, SyncMode, WalRecoveryMode};
use rocksdb::checkpoint::Checkpoint;
use rocksdb::{
    BlockBasedOptions, Cache, DBCompressionType, DataBlockIndexType, IteratorMode, Options, ReadOptions,
    SliceTransform, WriteBatch, WriteOptions, DB,
};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use tokio::sync::oneshot;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Settings that apply to a storage format 2 database only. A format-1
/// database is opened exactly as it always was, whatever is set here.
///
/// None of them is part of the on-disk format: a database written with any
/// combination opens, reads and writes the same with any other, and the
/// combination may change between one open and the next. The measurements
/// behind the defaults are in `docs/storage-format-2-tuning.md`.
///
/// A setting that needs another one that is off has no effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format2Tuning {
    /// Open the database with the prefix extractor
    /// [`keys::PREFIX_EXTRACTOR_NAME`]: the prefix of an element key is its
    /// collection (`00 01 cid`), and no other key has one. Table files
    /// written while it is on carry a prefix filter entry per collection
    /// beside the whole-key entries, which stay.
    pub prefix_extractor: bool,
    /// Scans inside one collection seek by prefix, so they skip the table
    /// files and memtables whose filter does not hold the collection. Has
    /// an effect only with `prefix_extractor`; every other iterator of the
    /// code base seeks in total order regardless.
    pub prefix_seek: bool,
    /// A bloom filter over the collection prefixes held in each memtable
    /// (a fiftieth of the write buffer). Has an effect only with
    /// `prefix_extractor`.
    pub memtable_prefix_bloom: bool,
    /// The same memtable bloom filter also holds every whole key, so a
    /// point read of a key that is not in the memtable does not search it.
    pub memtable_whole_key_filter: bool,
    /// Table files get a hash index inside each data block
    /// (`DataBlockIndexType::BinaryAndHash`) for point reads. Files written
    /// without it stay readable, and files written with it are readable
    /// without it.
    pub data_block_hash_index: bool,
    /// `SET` does not read the header it replaces when the key certainly
    /// has no per-element collection (no directory record in any memtable
    /// or table filter).
    pub blind_set: bool,
    /// Ask for a memtable flush once this many per-element collections
    /// have been removed whole since the last time; 0 never asks. Each
    /// removal writes a range tombstone, and the first read after it sorts
    /// all the range tombstones of the memtable again, so without a limit
    /// that read takes time in proportion to their number.
    pub teardown_flush_limit: u32,
    /// Compact the key range of one collection, on a background thread,
    /// when a scan of it stepped over this many removed element records,
    /// and over as many again for every 2,000 steps the scan took; 0 never
    /// does. At 2,000 that is a scan that met 2,000 more tombstones than
    /// it took steps; at 1, nearly any scan that met one. Every element
    /// removed from a hash, a set or a sorted set, and every changed
    /// score, leaves a tombstone that scans step over until a compaction
    /// reaches the bottom level, and RocksDB starts none for one small key
    /// range. A collection that loses eight times this many records
    /// without being scanned is scanned by the same thread, which applies
    /// the same rule. No command waits for any of it.
    pub churn_compaction_limit: u32,
    /// After a compaction made for `churn_compaction_limit` the background
    /// thread starts no other for this many times as long as that one
    /// took: at 19, it compacts for at most a twentieth of the time. Such
    /// a compaction rewrites every table file that overlaps the
    /// collection, and level 1 as a whole once the memtable is flushed
    /// over it, however small the collection is. 0 lets one compaction
    /// follow another at once.
    pub churn_compaction_rest: u32,
}

impl Format2Tuning {
    /// Everything off: a format-2 database opened with the RocksDB options
    /// of a format-1 database.
    pub const NONE: Format2Tuning = Format2Tuning {
        prefix_extractor: false,
        prefix_seek: false,
        memtable_prefix_bloom: false,
        memtable_whole_key_filter: false,
        data_block_hash_index: false,
        blind_set: false,
        teardown_flush_limit: 0,
        churn_compaction_limit: 0,
        churn_compaction_rest: 0,
    };

    /// The recommended settings.
    pub const RECOMMENDED: Format2Tuning = Format2Tuning {
        prefix_extractor: true,
        prefix_seek: true,
        memtable_prefix_bloom: true,
        memtable_whole_key_filter: true,
        data_block_hash_index: false,
        blind_set: true,
        teardown_flush_limit: 2000,
        churn_compaction_limit: 2000,
        churn_compaction_rest: 19,
    };

    /// True if a database must be opened with other RocksDB options than a
    /// format-1 database gets.
    fn changes_database_options(&self) -> bool {
        self.prefix_extractor || self.memtable_whole_key_filter || self.data_block_hash_index
    }

    fn engine(&self) -> EngineTuning {
        EngineTuning {
            seek_mode: if self.prefix_extractor && self.prefix_seek { SeekMode::Prefix } else { SeekMode::TotalOrder },
            blind_set: self.blind_set,
            teardown_flush_limit: self.teardown_flush_limit,
            churn_compaction_limit: self.churn_compaction_limit,
            churn_compaction_rest: self.churn_compaction_rest,
        }
    }
}

impl Default for Format2Tuning {
    fn default() -> Self {
        Format2Tuning::RECOMMENDED
    }
}

/// Fraction of the write buffer given to a memtable's bloom filter when
/// [`Format2Tuning::memtable_prefix_bloom`] or
/// [`Format2Tuning::memtable_whole_key_filter`] is on.
///
/// A fiftieth: 1.3 MiB for the default 64 MiB write buffer, which is ten
/// bits a key or more for a full memtable of small records. A tenth, the
/// value RocksDB's documentation suggests, read no faster and made a
/// batch of new element keys 13 to 35% slower to write, because the
/// filter no longer fits in the processor's cache
/// (`memtable_filter_size` in `tests/v2_tuning_bench.rs`).
const MEMTABLE_BLOOM_RATIO: f64 = 0.02;

/// Tuning and backup settings for [`RocksDBStorage`].
#[derive(Debug, Clone)]
pub struct StorageOptions {
    /// Size of the block cache, in bytes.
    pub block_cache_bytes: usize,
    /// Threads RocksDB may use for flushes and compactions.
    pub background_threads: usize,
    /// Directory that backups are written to. `None` uses a sibling of the
    /// database directory named `<database>-backups`.
    pub backup_dir: Option<PathBuf>,
    /// When writes are synced to disk.
    pub sync_mode: SyncMode,
    /// How often the background flusher syncs the write-ahead log. Only used
    /// with [`SyncMode::EverySec`].
    pub sync_interval: Duration,
    /// What opening does when the write-ahead log is damaged: replay it up
    /// to the damage and drop the rest (the default), or refuse to open.
    /// See [`WalRecoveryMode`] and [`RocksDBStorage::wal_findings`].
    pub wal_recovery: WalRecoveryMode,
    /// The storage format a new, empty database is created in: 2 (the
    /// default), or 1. It has no effect on a database that already exists,
    /// which always opens in the format its marker names, nor on unmarked
    /// data from before the marker existed, which is format 1.
    pub new_database_format: u32,
    /// Storage format 2 only: a set or hash with more entries than this is
    /// stored as one record per entry instead of inside its header record.
    /// A tuning setting, not part of the format: a database is readable and
    /// writable whatever it was written with.
    pub inline_max_entries: usize,
    /// Storage format 2 only: a set or hash whose header record would be
    /// longer than this many bytes is stored as one record per entry.
    pub inline_max_bytes: usize,
    /// Storage format 2 only: index and read settings. Format-1 databases
    /// ignore them.
    pub format2: Format2Tuning,
}

impl Default for StorageOptions {
    fn default() -> Self {
        Self {
            block_cache_bytes: 64 * 1024 * 1024,
            background_threads: num_cpus::get(),
            backup_dir: None,
            sync_mode: SyncMode::default(),
            sync_interval: Duration::from_secs(1),
            wal_recovery: WalRecoveryMode::default(),
            new_database_format: DEFAULT_NEW_FORMAT_VERSION,
            inline_max_entries: DEFAULT_INLINE_MAX_ENTRIES,
            inline_max_bytes: DEFAULT_INLINE_MAX_BYTES,
            format2: Format2Tuning::default(),
        }
    }
}

impl From<&Config> for StorageOptions {
    fn from(config: &Config) -> Self {
        Self {
            block_cache_bytes: config.block_cache_mb * 1024 * 1024,
            background_threads: config.thread_pool_size,
            backup_dir: config.backup_path.clone(),
            sync_mode: config.sync_mode,
            wal_recovery: config.wal_recovery,
            new_database_format: config.storage_format,
            format2: if config.format2_tuning { Format2Tuning::default() } else { Format2Tuning::NONE },
            ..Self::default()
        }
    }
}

/// What RocksDB dropped from a write-ahead log file while the database was
/// being opened in [`WalRecoveryMode::PointInTime`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalFinding {
    /// The log file, as RocksDB names it.
    pub file: String,
    /// The number of bytes RocksDB reported as dropped at this point. The
    /// records after it in the log were not replayed either.
    pub dropped_bytes: u64,
    /// RocksDB's reason, such as `Corruption: checksum mismatch`.
    pub reason: String,
}

impl WalFinding {
    /// True if what was found is a last record that ends where the file
    /// ends: what a crash or a power cut in the middle of a write leaves,
    /// and what recovery is for. Anything else is damage: the log holds
    /// bytes that are not what was written.
    ///
    /// A log that was cut short by something else looks the same as one
    /// cut short by a crash, and a log cut exactly between two records
    /// looks like a complete one: neither can be told apart from its
    /// contents, here or by RocksDB.
    pub fn is_incomplete_last_record(&self) -> bool {
        self.reason.contains("truncated header") || self.reason.contains("truncated record body")
    }
}

impl std::fmt::Display for WalFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {} ({} bytes dropped)", self.file, self.reason, self.dropped_bytes)
    }
}

/// Most of RocksDB's information log that is read after an open. What
/// recovery reports comes right after the dump of the options, well
/// within this.
const INFO_LOG_READ_LIMIT: u64 = 4 * 1024 * 1024;

/// What the open that just returned dropped from the write-ahead log,
/// read from RocksDB's own information log (`LOG` in the database
/// directory), which is new for every open and is flushed before the open
/// returns. RocksDB writes one line of the form
/// `<file>: dropping <n> bytes; <status>` for each point at which it stops
/// reading a log file; this crate has no other way to learn of it.
///
/// An information log that cannot be read gives no findings: this is a
/// report, and never a reason not to open.
fn wal_findings_of_last_open(path: &Path) -> Vec<WalFinding> {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path.join("LOG")) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    if file.take(INFO_LOG_READ_LIMIT).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    String::from_utf8_lossy(&bytes).lines().filter_map(parse_wal_drop_line).collect()
}

/// A line of RocksDB's information log that reports bytes dropped from a
/// write-ahead log file, such as
/// `2026/01/01-00:00:00.000000 1f8 [WARN] [db/db_impl/db_impl_open.cc:971] /db/000004.log: dropping 11920 bytes; Corruption: checksum mismatch`.
fn parse_wal_drop_line(line: &str) -> Option<WalFinding> {
    const DROPPING: &str = ": dropping ";
    const BYTES: &str = " bytes; ";
    let at = line.find(DROPPING)?;
    let rest = &line[at + DROPPING.len()..];
    let end = rest.find(BYTES)?;
    let dropped_bytes = rest[..end].parse().ok()?;
    let reason = rest[end + BYTES.len()..].trim().to_string();
    // The file name follows the source location in brackets.
    let before = &line[..at];
    let file = before.rfind("] ").map_or(before, |start| &before[start + 2..]);
    let file = file.strip_prefix("(ignoring error) ").unwrap_or(file).trim();
    if !file.ends_with(".log") {
        return None;
    }
    Some(WalFinding { file: file.to_string(), dropped_bytes, reason })
}

/// Report what recovery dropped. Damage is an error; a last record cut
/// off at the end of the file is what recovery after a crash looks like.
fn log_wal_findings(findings: &[WalFinding]) {
    for finding in findings {
        if finding.is_incomplete_last_record() {
            log::warn!(
                "The write-ahead log {} ends in an incomplete record ({}; {} bytes dropped). \
                 That is what a crash or a power cut during a write leaves; the write was dropped.",
                finding.file,
                finding.reason,
                finding.dropped_bytes
            );
        } else {
            log::error!(
                "WRITE-AHEAD LOG DAMAGED: {}: {} ({} bytes dropped). Recovery stopped at the damage: \
                 every write recorded after it has been discarded and is lost. The database is open with \
                 the writes recorded before it. If the lost writes matter, stop and restore a backup. \
                 To refuse to start on a damaged log instead, set DISKDB_WAL_RECOVERY=strict.",
                finding.file,
                finding.reason,
                finding.dropped_bytes
            );
        }
    }
}

/// True if the write-ahead log is what kept a strict open of the database
/// at `path` from succeeding. RocksDB's error does not say (it is
/// `Corruption: checksum mismatch` for a log as for a table file), so the
/// database is opened once more, read-only and with point-in-time
/// recovery: the same open in every respect but the treatment of the log,
/// and one that writes nothing. If that one succeeds, the log was the
/// reason.
fn refused_for_its_log(options: &StorageOptions, path: &Path, as_format2: bool) -> bool {
    if !path.join("CURRENT").exists() {
        return false;
    }
    let lenient = StorageOptions { wal_recovery: WalRecoveryMode::PointInTime, ..options.clone() };
    let opts = if as_format2 { format2_database_options(&lenient) } else { database_options(&lenient) };
    DB::open_for_read_only(&opts, path, false).is_ok()
}

/// The error of an open that RocksDB refused in [`WalRecoveryMode::Strict`]
/// because of the write-ahead log, with what to do about it.
fn strict_open_error(path: &Path, error: rocksdb::Error) -> DiskDBError {
    DiskDBError::Database(format!(
        "{}. The database at {} was opened with strict write-ahead log recovery \
         (DISKDB_WAL_RECOVERY=strict), which refuses to open when the log is damaged or ends in an \
         incomplete record. Nothing was changed. If this follows a crash or a power cut, the last write \
         was probably cut off: start once with DISKDB_WAL_RECOVERY=point-in-time to recover everything \
         recorded before that point. Otherwise the log is damaged, and point-in-time recovery will discard \
         every write recorded after the damage: consider restoring a backup",
        error,
        path.display()
    ))
}

/// State shared between the storage and its background WAL flusher.
#[derive(Default)]
struct SyncState {
    /// Set by a write that was not synced; cleared when the WAL is synced.
    dirty: AtomicBool,
    /// Number of WAL syncs the flusher has completed.
    syncs: AtomicU64,
    /// True while the flusher thread is alive.
    running: AtomicBool,
    /// Number of WAL syncs in progress or about to start. See [`SyncGuard`].
    syncing: AtomicUsize,
    /// Held by whoever is applying an unsynced write: an async task writing
    /// on its own thread, or the writer thread working through its queue.
    /// It is what keeps the number of async worker threads that can be
    /// stuck in a write at one.
    write_token: Mutex<()>,
    /// True while an async task is applying a write on its own thread.
    inline_write: AtomicBool,
    /// Number of writes that were handed to the writer thread.
    queued_writes: AtomicU64,
    /// When the WAL was last synced, by the flusher or by `flush`, in
    /// milliseconds since 1970; 0 before the first sync.
    last_sync_ms: AtomicU64,
    /// Number of WAL syncs of the flusher that failed.
    sync_failures: AtomicU64,
}

/// Backups since the database was opened, for [`Storage::stats`].
#[derive(Default)]
struct BackupState {
    /// Seconds since 1970 at the end of the last successful backup.
    last_success: AtomicU64,
    /// 0: none was taken, 1: the last one succeeded, 2: it failed.
    last_outcome: AtomicUsize,
    completed: AtomicU64,
    failed: AtomicU64,
    in_progress: AtomicUsize,
}

fn unix_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl SyncState {
    /// Announce a WAL sync and wait until no write is being applied on an
    /// async task's own thread. Until the guard is dropped every write goes
    /// to the writer thread. Must be called from a thread that may block.
    ///
    /// `syncing` and `inline_write` are a Dekker-style handshake: a writer
    /// raises `inline_write` and then reads `syncing`, the syncer raises
    /// `syncing` and then reads `inline_write`, so at least one of them sees
    /// the other and an inline write never overlaps the sync.
    fn begin_sync(self: &Arc<Self>) -> SyncGuard {
        self.syncing.fetch_add(1, Ordering::SeqCst);
        // An inline write that got in first is normally over in microseconds.
        let mut spins = 0u32;
        while self.inline_write.load(Ordering::SeqCst) {
            if spins < 64 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_micros(50));
            }
            spins = spins.saturating_add(1);
        }
        SyncGuard(self.clone())
    }
}

/// Held for the duration of a WAL sync. See [`SyncState::begin_sync`].
struct SyncGuard(Arc<SyncState>);

impl Drop for SyncGuard {
    fn drop(&mut self) {
        self.0.syncing.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A view of the background WAL flusher that outlives the storage it came
/// from, so callers can check that the flusher stopped.
#[derive(Clone)]
pub struct WalFlusherProbe(Arc<SyncState>);

impl WalFlusherProbe {
    /// Number of WAL syncs the background flusher has completed.
    pub fn sync_count(&self) -> u64 {
        self.0.syncs.load(Ordering::SeqCst)
    }

    /// True while the flusher thread is alive.
    pub fn is_running(&self) -> bool {
        self.0.running.load(Ordering::SeqCst)
    }

    /// Number of unsynced writes that were applied by the writer thread
    /// instead of on the caller's own thread, because another write or a
    /// WAL sync was in progress when they arrived.
    pub fn queued_write_count(&self) -> u64 {
        self.0.queued_writes.load(Ordering::SeqCst)
    }
}

/// The background thread that syncs the WAL for [`SyncMode::EverySec`].
struct WalFlusher {
    /// Dropping the sender wakes the thread and tells it to exit.
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl WalFlusher {
    fn start(db: &Arc<DB>, state: Arc<SyncState>, interval: Duration) -> Result<Self> {
        // The thread holds only a weak reference, so it never keeps the
        // database open on its own.
        let db: Weak<DB> = Arc::downgrade(db);
        let (stop, stopped) = mpsc::channel::<()>();
        state.running.store(true, Ordering::SeqCst);
        let thread_state = state.clone();
        let spawned = std::thread::Builder::new()
            .name("diskdb-wal-sync".to_string())
            .spawn(move || {
                let state = thread_state;
                loop {
                    let stopping = match stopped.recv_timeout(interval) {
                        Err(RecvTimeoutError::Timeout) => false,
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => true,
                    };
                    // Skip the sync when nothing was written since the last one.
                    if state.dirty.swap(false, Ordering::SeqCst) {
                        match db.upgrade() {
                            Some(db) => match {
                                // Writes that arrive during the sync wait
                                // for it on the writer thread, not on an
                                // async worker thread.
                                let _syncing = state.begin_sync();
                                db.flush_wal(true)
                            } {
                                Ok(()) => {
                                    state.syncs.fetch_add(1, Ordering::SeqCst);
                                    state.last_sync_ms.store(unix_millis(), Ordering::Relaxed);
                                }
                                Err(e) => {
                                    // Leave it marked so the next tick retries.
                                    state.dirty.store(true, Ordering::SeqCst);
                                    state.sync_failures.fetch_add(1, Ordering::Relaxed);
                                    log::error!("WAL sync failed: {}", e);
                                }
                            },
                            None => break,
                        }
                    }
                    if stopping {
                        break;
                    }
                }
                state.running.store(false, Ordering::SeqCst);
            });
        match spawned {
            Ok(thread) => Ok(Self { stop: Some(stop), thread: Some(thread) }),
            Err(e) => {
                state.running.store(false, Ordering::SeqCst);
                Err(DiskDBError::Io(e))
            }
        }
    }
}

impl Drop for WalFlusher {
    fn drop(&mut self) {
        // Wake the thread, let it do a last sync of anything unsynced, and
        // wait for it so that no reference to the database outlives the storage.
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One unsynced write waiting for the writer thread.
enum WriteJob {
    Write(WriteBatch, oneshot::Sender<std::result::Result<(), rocksdb::Error>>),
    Stop,
}

/// The thread that applies the unsynced writes that must not run on the
/// thread of the task that issued them. See [`WritePath::write`].
struct WriterThread {
    queue: mpsc::Sender<WriteJob>,
    thread: Option<JoinHandle<()>>,
}

impl WriterThread {
    fn start(db: &Arc<DB>, state: Arc<SyncState>) -> Result<Self> {
        let db = db.clone();
        let (queue, jobs) = mpsc::channel::<WriteJob>();
        let thread = std::thread::Builder::new()
            .name("diskdb-wal-write".to_string())
            .spawn(move || {
                while let Ok(first) = jobs.recv() {
                    // Waits for a write that an async task is applying on
                    // its own thread, then works through everything queued
                    // behind it. While the queue is being worked on, new
                    // writes join it.
                    let _token = state.write_token.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let mut next = Some(first);
                    while let Some(job) = next.take().or_else(|| jobs.try_recv().ok()) {
                        match job {
                            WriteJob::Write(batch, done) => {
                                // The issuer may have gone away (its task
                                // was aborted); the write is applied anyway.
                                let _ = done.send(db.write(batch));
                            }
                            WriteJob::Stop => return,
                        }
                    }
                }
            })
            .map_err(DiskDBError::Io)?;
        Ok(Self { queue, thread: Some(thread) })
    }
}

impl Drop for WriterThread {
    fn drop(&mut self) {
        // The thread holds a reference to the database: wait for it, so
        // that none outlives the storage.
        let _ = self.queue.send(WriteJob::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The one way a change reaches the database: a `WriteBatch`, applied
/// according to the sync policy. Every storage format writes through it.
#[derive(Clone)]
pub(crate) struct WritePath {
    db: Arc<DB>,
    sync_mode: SyncMode,
    sync_state: Arc<SyncState>,
    /// Where unsynced writes go when they cannot be applied inline. `None`
    /// with [`SyncMode::Always`], which has no unsynced writes.
    queue: Option<mpsc::Sender<WriteJob>>,
}

impl WritePath {
    /// Apply a write according to the sync policy. In every mode the write
    /// has reached the WAL, and so the operating system, when this returns.
    ///
    /// With [`SyncMode::Always`] the write waits for a disk sync, so it runs
    /// on the blocking pool instead of an async worker thread.
    ///
    /// An unsynced write appends to the WAL with a `write` system call and
    /// to the memtable. That normally takes microseconds, so it is done
    /// inline, on the thread of the task that issued it. But it can block:
    /// the operating system can hold a `write` back for as long as a sync of
    /// the same file or of a busy disk takes (seconds have been measured on
    /// macOS), and RocksDB itself delays writes when flushes fall behind.
    /// A blocked async worker thread serves no other connection, so:
    ///
    /// - only one write at a time is applied inline. A write that arrives
    ///   while another is in progress is queued for the writer thread and
    ///   awaited, which blocks nothing. However long a write is held back,
    ///   at most one async worker thread is stuck in it;
    /// - while this process is syncing the WAL itself, when a `write` is
    ///   known to wait, no write is applied inline at all.
    pub(crate) async fn write(&self, batch: WriteBatch) -> Result<()> {
        match self.sync_mode {
            SyncMode::Always => {
                let db = self.db.clone();
                tokio::task::spawn_blocking(move || {
                    let mut opts = WriteOptions::default();
                    opts.set_sync(true);
                    db.write_opt(batch, &opts)
                })
                .await
                .map_err(|e| DiskDBError::Database(format!("Write task failed: {}", e)))??;
            }
            SyncMode::EverySec => {
                self.write_unsynced(batch).await?;
                self.sync_state.dirty.store(true, Ordering::SeqCst);
            }
            SyncMode::No => {
                // Nothing syncs the WAL in this mode except `flush`.
                self.write_unsynced(batch).await?;
            }
        }
        Ok(())
    }

    async fn write_unsynced(&self, batch: WriteBatch) -> Result<()> {
        let state = &self.sync_state;
        let Some(queue) = &self.queue else {
            return Ok(self.db.write(batch)?);
        };
        if let Ok(token) = state.write_token.try_lock() {
            state.inline_write.store(true, Ordering::SeqCst);
            if state.syncing.load(Ordering::SeqCst) == 0 {
                let written = self.db.write(batch);
                state.inline_write.store(false, Ordering::SeqCst);
                drop(token);
                return Ok(written?);
            }
            state.inline_write.store(false, Ordering::SeqCst);
        }
        state.queued_writes.fetch_add(1, Ordering::SeqCst);
        let (done, written) = oneshot::channel();
        queue
            .send(WriteJob::Write(batch, done))
            .map_err(|_| DiskDBError::Database("The database is closing".to_string()))?;
        written.await.map_err(|_| DiskDBError::Database("The database is closing".to_string()))??;
        Ok(())
    }
}

pub struct RocksDBStorage {
    // Declared before `db` so the flusher and the writer thread are stopped
    // and joined while the database is still open.
    _flusher: Option<WalFlusher>,
    _writer: Option<WriterThread>,
    db: Arc<DB>,
    backup_dir: PathBuf,
    /// Held while a backup is being written. See [`Storage::backup`].
    backups: Arc<Mutex<()>>,
    backup_state: Arc<BackupState>,
    sync_mode: SyncMode,
    sync_state: Arc<SyncState>,
    format: FormatMarker,
    /// What the database was opened with. Meaningful for format 2 only.
    format2: Format2Tuning,
    write_path: WritePath,
    /// The command engine of a format-2 database. `None` for format 1,
    /// whose commands run on `get` and `set` below.
    v2: Option<V2Engine>,
    /// What recovery dropped from the write-ahead log at this open.
    wal_findings: Vec<WalFinding>,
}

impl RocksDBStorage {
    /// Open (or create) a database with the default options.
    pub fn new<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::with_options(path, &StorageOptions::default())
    }

    /// Open (or create) a database with explicit tuning and backup settings.
    pub fn with_options<P: AsRef<Path>>(path: P, options: &StorageOptions) -> Result<Self> {
        let path = path.as_ref();
        if !matches!(options.new_database_format, 1 | 2) {
            return Err(DiskDBError::Config(format!(
                "Invalid storage format {} for a new database: expected 1 or 2",
                options.new_database_format
            )));
        }

        // A migration that was interrupted between its two renames leaves
        // no directory at `path`; opening would create an empty database
        // there. Refuse while anything of a migration is left.
        if let Some(unfinished) = crate::storage::migrate::unfinished_migration(path) {
            return Err(DiskDBError::Database(unfinished));
        }

        // Which options a database is opened with depends on its format,
        // and its format is in the marker, which can only be read from an
        // open database. A directory with no database in it becomes one of
        // the configured format; anything else is opened as format 1 first.
        // If the marker then says otherwise, the database is closed and
        // opened again with the options of its real format.
        let tuned = options.format2.changes_database_options();
        let mut as_format2 = tuned && options.new_database_format == 2 && !path.join("CURRENT").exists();
        let mut attempts = 0;
        let mut wal_findings = Vec::new();
        let (db, format) = loop {
            let opts = if as_format2 { format2_database_options(options) } else { database_options(options) };
            let db = DB::open(&opts, path).map_err(|e| {
                if options.wal_recovery == WalRecoveryMode::Strict && refused_for_its_log(options, path, as_format2) {
                    strict_open_error(path, e)
                } else {
                    DiskDBError::from(e)
                }
            })?;
            // The log is replayed by the first open that finds it; a second
            // open, for the other format's options, finds it replayed.
            wal_findings.extend(wal_findings_of_last_open(path));
            // Before anything else touches the data: refuse a format this
            // binary cannot handle, and stamp a new or unmarked database.
            let format = check_or_stamp_format(&db, options.new_database_format)?;
            let is_format2 = tuned && uses_format2_layout(&format);
            if is_format2 == as_format2 {
                break (db, format);
            }
            attempts += 1;
            if attempts > 2 {
                // The marker is never rewritten, so this cannot happen
                // unless the directory is being replaced underneath.
                return Err(DiskDBError::Database(format!(
                    "The storage format marker of {} changed while the database was being opened",
                    path.display()
                )));
            }
            drop(db);
            as_format2 = is_format2;
        };

        log_wal_findings(&wal_findings);

        let backup_dir = options
            .backup_dir
            .clone()
            .unwrap_or_else(|| default_backup_dir(path));

        let db = Arc::new(db);
        let sync_state = Arc::new(SyncState::default());
        let flusher = match options.sync_mode {
            SyncMode::EverySec => Some(WalFlusher::start(
                &db,
                sync_state.clone(),
                options.sync_interval.max(Duration::from_millis(1)),
            )?),
            SyncMode::Always | SyncMode::No => None,
        };

        let writer = match options.sync_mode {
            SyncMode::EverySec | SyncMode::No => Some(WriterThread::start(&db, sync_state.clone())?),
            SyncMode::Always => None,
        };
        let write_path = WritePath {
            db: db.clone(),
            sync_mode: options.sync_mode,
            sync_state: sync_state.clone(),
            queue: writer.as_ref().map(|writer| writer.queue.clone()),
        };
        // The marker's minimum reader version names the layout of the data:
        // anything a format-1 reader may use is format-1 data, whatever the
        // format version says. See `uses_format2_layout`.
        let v2 = if uses_format2_layout(&format) {
            let v2_options =
                V2Options { inline_max_entries: options.inline_max_entries, inline_max_bytes: options.inline_max_bytes };
            // Prefix seeks are only right on a database that was opened
            // with the extractor, which `as_format2` says this one was.
            let tuning = if as_format2 {
                options.format2.engine()
            } else {
                EngineTuning { seek_mode: SeekMode::TotalOrder, ..options.format2.engine() }
            };
            Some(V2Engine::open(db.clone(), write_path.clone(), v2_options, tuning, format)?)
        } else {
            None
        };

        Ok(Self {
            _flusher: flusher,
            _writer: writer,
            db,
            backup_dir,
            backups: Arc::new(Mutex::new(())),
            backup_state: Arc::new(BackupState::default()),
            sync_mode: options.sync_mode,
            sync_state,
            format,
            format2: options.format2,
            write_path,
            v2,
            wal_findings,
        })
    }

    /// The storage format marker of the open database: as found (or
    /// written) when it was opened, or
    /// [`FormatMarker::FORMAT2_WITH_EXPIRY`] once a command has given a key
    /// of a format-2 database its first expiry time.
    pub fn format(&self) -> FormatMarker {
        match &self.v2 {
            Some(v2) => v2.marker(),
            None => self.format,
        }
    }

    /// What RocksDB dropped from the write-ahead log while this database
    /// was being opened: empty after a clean stop, and after a crash that
    /// left only complete records. Each finding was logged when the
    /// database was opened, as an error unless
    /// [`WalFinding::is_incomplete_last_record`].
    ///
    /// With [`WalRecoveryMode::Strict`] this is always empty: such a log
    /// keeps the database from opening.
    pub fn wal_findings(&self) -> &[WalFinding] {
        &self.wal_findings
    }

    /// The sync policy this database was opened with.
    pub fn sync_mode(&self) -> SyncMode {
        self.sync_mode
    }

    /// A handle for observing the background WAL flusher. It stays valid
    /// after the storage is dropped. With a mode other than
    /// [`SyncMode::EverySec`] there is no flusher and it never reports one.
    pub fn wal_flusher_probe(&self) -> WalFlusherProbe {
        WalFlusherProbe(self.sync_state.clone())
    }

    /// Apply a write according to the sync policy.
    async fn write(&self, batch: WriteBatch) -> Result<()> {
        self.write_path.write(batch).await
    }

    /// Run the consistency checker of storage format 2 on the open
    /// database: every header, directory record and element record is read
    /// and checked against the others. `None` for a format-1 database,
    /// which has nothing of the kind to check.
    ///
    /// The check reads the whole database through a snapshot. It is meant
    /// for tests and tools, not for a serving path.
    pub fn check(&self) -> Result<Option<CheckReport>> {
        self.v2.as_ref().map(|v2| v2.check()).transpose()
    }

    /// What the format-2 engine has done to per-element collections since
    /// the database was opened. `None` for a format-1 database.
    pub fn format2_counters(&self) -> Option<EngineCounters> {
        self.v2.as_ref().map(|v2| v2.counters())
    }

    /// Compact the whole database into its bottom level, and wait for it.
    /// For tools, tests and measurements: the server never needs it, since
    /// RocksDB compacts in the background.
    pub fn compact(&self) {
        self.db.compact_range::<&[u8], &[u8]>(None, None);
    }

    /// Wait until the background thread of
    /// [`Format2Tuning::churn_compaction_limit`] has finished every
    /// compaction asked for so far, for at most `at_most`. True if it has,
    /// or if the database has no such thread. For tests and measurements.
    #[doc(hidden)]
    pub fn wait_for_churn_compactions(&self, at_most: Duration) -> bool {
        self.v2.as_ref().map_or(true, |v2| v2.wait_for_churn_compactions(at_most))
    }

    /// A numeric RocksDB property of the open database, such as
    /// `rocksdb.cur-size-all-mem-tables`. `None` if RocksDB has no such
    /// property. For diagnostics and measurements.
    pub fn rocksdb_property(&self, name: &str) -> Option<u64> {
        self.db.property_int_value(name).ok().flatten()
    }

    /// The format-2 settings in effect for this database: `None` for a
    /// format-1 database, which has none.
    pub fn format2_tuning(&self) -> Option<Format2Tuning> {
        self.v2.as_ref().map(|_| self.format2)
    }

    /// The format-2 engine, for tests inside the crate.
    #[cfg(test)]
    pub(crate) fn v2_engine(&self) -> Option<&V2Engine> {
        self.v2.as_ref()
    }

    /// Directory that [`Storage::backup`] writes to.
    pub fn backup_dir(&self) -> &Path {
        &self.backup_dir
    }
}

/// The RocksDB options every database was opened with before storage
/// format 2 had options of its own, and the options a format-1 database is
/// still opened with. Nothing in here may depend on
/// [`StorageOptions::format2`].
///
/// Public for tests and measurements, which open a database directory with
/// RocksDB directly and need the options the server would use.
#[doc(hidden)]
pub fn database_options(options: &StorageOptions) -> Options {
    let mut opts = Options::default();
    opts.create_if_missing(true);
    // LZ4 is cheap enough to leave on for every level. Files written with
    // another codec by an earlier version stay readable.
    opts.set_compression_type(DBCompressionType::Lz4);
    opts.increase_parallelism(options.background_threads.clamp(1, 64) as i32);
    set_wal_recovery(&mut opts, options.wal_recovery);

    let mut table = BlockBasedOptions::default();
    // Most commands are point lookups; a bloom filter lets a lookup for a
    // missing key skip reading data blocks.
    table.set_bloom_filter(10.0, false);
    table.set_block_cache(&Cache::new_lru_cache(options.block_cache_bytes));
    opts.set_block_based_table_factory(&table);
    opts
}

/// The RocksDB options of a format-2 database: those of
/// [`database_options`], and what [`StorageOptions::format2`] adds.
///
/// Public for tests and measurements, like [`database_options`].
#[doc(hidden)]
pub fn format2_database_options(options: &StorageOptions) -> Options {
    let tuning = &options.format2;
    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.set_compression_type(DBCompressionType::Lz4);
    opts.increase_parallelism(options.background_threads.clamp(1, 64) as i32);
    set_wal_recovery(&mut opts, options.wal_recovery);

    let mut table = BlockBasedOptions::default();
    table.set_bloom_filter(10.0, false);
    format2_table_settings(tuning, &mut table);
    table.set_block_cache(&Cache::new_lru_cache(options.block_cache_bytes));
    opts.set_block_based_table_factory(&table);

    format2_prefix_extractor(tuning, &mut opts);
    let memtable_prefix_bloom = tuning.prefix_extractor && tuning.memtable_prefix_bloom;
    if memtable_prefix_bloom || tuning.memtable_whole_key_filter {
        opts.set_memtable_prefix_bloom_ratio(MEMTABLE_BLOOM_RATIO);
        opts.set_memtable_whole_key_filtering(tuning.memtable_whole_key_filter);
    }
    opts
}

/// How RocksDB replays the write-ahead log when it opens the database.
fn set_wal_recovery(opts: &mut Options, mode: WalRecoveryMode) {
    opts.set_wal_recovery_mode(match mode {
        // RocksDB's default, set anyway so that it does not depend on it.
        WalRecoveryMode::PointInTime => rocksdb::DBRecoveryMode::PointInTime,
        WalRecoveryMode::Strict => rocksdb::DBRecoveryMode::AbsoluteConsistency,
    });
}

/// What `tuning` changes in how the table files of a format-2 database are
/// written, apart from the prefix extractor. For
/// [`format2_database_options`], and for a migration, which writes the
/// table files a server will read.
pub(crate) fn format2_table_settings(tuning: &Format2Tuning, table: &mut BlockBasedOptions) {
    // Whole keys stay in the filter: every point read of a header or of an
    // element uses it. With a prefix extractor the same filter also gets
    // one entry per collection in the file.
    table.set_whole_key_filtering(true);
    if tuning.data_block_hash_index {
        table.set_data_block_index_type(DataBlockIndexType::BinaryAndHash);
    }
}

/// The prefix extractor of a format-2 database, if `tuning` has one. Table
/// files written under it carry a prefix filter entry per collection.
pub(crate) fn format2_prefix_extractor(tuning: &Format2Tuning, opts: &mut Options) {
    if tuning.prefix_extractor {
        opts.set_prefix_extractor(SliceTransform::create(
            keys::PREFIX_EXTRACTOR_NAME,
            keys::prefix_of,
            Some(keys::prefix_in_domain),
        ));
    }
}

/// True if the data under `marker` is laid out as storage format 2, so
/// that commands must run on the format-2 engine.
///
/// The layout is named by `min_reader_version`, not by `format_version`: a
/// marker promises that a binary supporting `min_reader_version` can use the
/// data, so a database marked `(2, 1)` holds data a format-1 binary can use,
/// which is format-1 data. Format 2 itself is a breaking change and is
/// marked `(2, 2)`.
fn uses_format2_layout(marker: &FormatMarker) -> bool {
    marker.min_reader_version >= 2
}

/// Apply the open-time format rules and return the database's marker.
/// `new_database_format` is the format an empty database is created in.
///
/// This reads and writes the marker with the raw database handle, below the
/// reserved-key guard that client commands go through.
fn check_or_stamp_format(db: &DB, new_database_format: u32) -> Result<FormatMarker> {
    if let Some(bytes) = db.get(FORMAT_MARKER_KEY)? {
        let marker = FormatMarker::decode(&bytes)?;
        marker.check_supported()?;
        if marker.format_version > MAX_SUPPORTED_FORMAT_VERSION {
            log::warn!(
                "Database is at {}; this binary supports up to format version {} and leaves the marker as it is",
                marker,
                MAX_SUPPORTED_FORMAT_VERSION
            );
        }
        // Never rewritten here, in particular never downward.
        return Ok(marker);
    }

    // No marker. Every database gets one when it is created, so any entry at
    // all means data from before the marker existed (format version 0).
    // The probe must see a key of any kind, so it seeks in total order:
    // the database may be open with a prefix extractor.
    let mut total_order = ReadOptions::default();
    total_order.set_total_order_seek(true);
    let mut entries = db.iterator_opt(IteratorMode::Start, total_order);
    let has_data = match entries.next() {
        Some(entry) => {
            entry?;
            true
        }
        None => false,
    };
    drop(entries);

    // Unmarked data is format-1 data whatever a new database would get.
    let marker = if has_data { FormatMarker::CURRENT } else { FormatMarker::for_new_database(new_database_format) };
    // Written once per database, so make it durable whatever the sync mode.
    let mut sync = WriteOptions::default();
    sync.set_sync(true);
    db.put_opt(FORMAT_MARKER_KEY, marker.encode(), &sync)?;
    if has_data {
        log::info!("Unmarked database (storage format version 0) stamped as {}", marker);
    } else {
        log::info!("New database stamped as {}", marker);
    }
    Ok(marker)
}

/// Refuse client access to the namespace reserved for internal records.
/// Every key-taking [`Storage`] method of [`RocksDBStorage`] calls this first.
fn check_user_key(key: &str) -> Result<()> {
    if format::is_reserved_key(key.as_bytes()) {
        Err(DiskDBError::Command(
            "Invalid key: keys starting with a NUL byte are reserved for internal use".to_string(),
        ))
    } else {
        Ok(())
    }
}

/// The RocksDB properties [`Storage::stats`] reports: the name of the gauge,
/// the property, and what it is. All are numbers RocksDB keeps anyway;
/// reading one costs a short lock inside RocksDB and no disk access.
const STORAGE_GAUGES: [(&str, &str, &str); 13] = [
    (
        "rocksdb_estimated_keys",
        "rocksdb.estimate-num-keys",
        "RocksDB's estimate of its number of records. Not the number of keys: in storage format 2 every element of a large collection is a record of its own, and records that were overwritten or removed count until a compaction drops them. DBSIZE gives the exact number of keys.",
    ),
    ("rocksdb_sst_files_bytes", "rocksdb.total-sst-files-size", "Size of all table files on disk."),
    ("rocksdb_live_sst_files_bytes", "rocksdb.live-sst-files-size", "Size of the table files of the current version."),
    ("rocksdb_live_data_bytes", "rocksdb.estimate-live-data-size", "RocksDB's estimate of the size of the live data."),
    ("rocksdb_memtable_bytes", "rocksdb.cur-size-all-mem-tables", "Size of the memtables, active and waiting to be flushed."),
    ("rocksdb_block_cache_bytes", "rocksdb.block-cache-usage", "Memory used by the block cache."),
    (
        "rocksdb_pending_compaction_bytes",
        "rocksdb.estimate-pending-compaction-bytes",
        "Bytes that compactions have yet to rewrite. RocksDB slows writes down, then stops them, when this grows too large.",
    ),
    ("rocksdb_level0_files", "rocksdb.num-files-at-level0", "Table files in level 0. Many of them slow reads down and, past a limit, writes."),
    ("rocksdb_running_compactions", "rocksdb.num-running-compactions", "Compactions running now."),
    ("rocksdb_running_flushes", "rocksdb.num-running-flushes", "Memtable flushes running now."),
    (
        "rocksdb_write_stopped",
        "rocksdb.is-write-stopped",
        "1 while RocksDB has stopped all writes to let flushes or compactions catch up, else 0.",
    ),
    (
        "rocksdb_delayed_write_rate",
        "rocksdb.actual-delayed-write-rate",
        "The write rate in bytes per second RocksDB is holding writes down to; 0 when it is not slowing them.",
    ),
    (
        "rocksdb_background_errors",
        "rocksdb.background-errors",
        "Flushes and compactions that failed since the database was opened. Above 0, check the disk and the log.",
    ),
];

/// The number of user keys in the database, for `DBSIZE`: every record
/// whose key is not in the reserved namespace and, in format 2, whose
/// header has not expired at `now_ms`. Reads every such record once,
/// through one iterator, which is a consistent view of the database.
pub(crate) fn count_user_keys(db: &DB, format2: bool, now_ms: u64) -> Result<u64> {
    // Keys of every prefix are wanted: the database may be open with a
    // prefix extractor.
    let mut options = ReadOptions::default();
    options.set_total_order_seek(true);
    // Counting must not push what the commands use out of the block cache.
    options.fill_cache(false);
    let mut iterator = db.raw_iterator_opt(options);
    let mut count = 0u64;
    // The empty key sorts before the reserved namespace, every other user
    // key after it.
    iterator.seek_to_first();
    let mut skipped_reserved = false;
    while let Some(key) = iterator.key() {
        if format::is_reserved_key(key) {
            if skipped_reserved {
                return Err(DiskDBError::Database("The key order of the database is broken".to_string()));
            }
            // Step over the whole reserved namespace at once.
            skipped_reserved = true;
            iterator.seek([format::RESERVED_KEY_PREFIX + 1]);
            continue;
        }
        let live = match (format2, iterator.value()) {
            (false, _) => true,
            (true, Some(record)) => {
                let header = crate::storage::v2::header::Header::decode(record)
                    .map_err(|e| keys::corrupt(&String::from_utf8_lossy(key), e))?;
                !header.is_expired(now_ms)
            }
            (true, None) => return Err(DiskDBError::Database("A record has no value".to_string())),
        };
        if live {
            count += 1;
        }
        iterator.next();
    }
    iterator.status()?;
    Ok(count)
}

/// `<database>-backups`, next to the database directory.
fn default_backup_dir(db_path: &Path) -> PathBuf {
    // Rebuilding from components drops any trailing separator.
    let normalized: PathBuf = db_path.components().collect();
    let mut name: OsString = normalized.into_os_string();
    name.push("-backups");
    PathBuf::from(name)
}

/// Backup names become directory names, so they are restricted to characters
/// that cannot escape the backup directory.
///
/// A name may not end in `.tmp` either: RocksDB builds the backup `x` in
/// the directory `x.tmp`, which it empties first, so taking the backup `x`
/// would destroy a backup that was named `x.tmp`.
fn validate_backup_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && !name.to_ascii_lowercase().ends_with(".tmp")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if valid {
        Ok(())
    } else {
        Err(DiskDBError::Command(
            "Invalid backup name: use 1-64 letters, digits, '-', '_' or '.', not starting with '.' and not ending in '.tmp'"
                .to_string(),
        ))
    }
}

/// The path for a backup that was given no name: `backup-<milliseconds
/// since 1970>`, with `-2`, `-3`, ... appended if a backup of that
/// millisecond exists already.
fn unused_backup_name(backup_dir: &Path) -> PathBuf {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let mut target = backup_dir.join(format!("backup-{}", millis));
    let mut attempt = 2u32;
    while target.exists() {
        target = backup_dir.join(format!("backup-{}-{}", millis, attempt));
        attempt += 1;
    }
    target
}

#[async_trait]
impl Storage for RocksDBStorage {
    async fn get(&self, key: &str) -> Result<Option<DataType>> {
        if let Some(v2) = &self.v2 {
            return v2.whole_value(key);
        }
        check_user_key(key)?;
        match self.db.get(key.as_bytes())? {
            Some(value) => {
                let data: DataType = bincode::deserialize(&value)
                    .map_err(|e| DiskDBError::Database(format!("Deserialization error: {}", e)))?;
                Ok(Some(data))
            }
            None => Ok(None),
        }
    }

    async fn set(&self, key: &str, value: DataType) -> Result<()> {
        if let Some(v2) = &self.v2 {
            return v2.replace_whole_value(key, &value).await;
        }
        check_user_key(key)?;
        let serialized = bincode::serialize(&value)
            .map_err(|e| DiskDBError::Database(format!("Serialization error: {}", e)))?;
        let mut batch = WriteBatch::default();
        batch.put(key.as_bytes(), serialized);
        self.write(batch).await
    }

    async fn delete(&self, key: &str) -> Result<bool> {
        if let Some(v2) = &self.v2 {
            return Ok(v2.delete_keys(std::slice::from_ref(&key.to_string())).await? > 0);
        }
        check_user_key(key)?;
        let exists = self.exists(key).await?;
        if exists {
            let mut batch = WriteBatch::default();
            batch.delete(key.as_bytes());
            self.write(batch).await?;
        }
        Ok(exists)
    }

    async fn exists(&self, key: &str) -> Result<bool> {
        if let Some(v2) = &self.v2 {
            return Ok(v2.count_existing(std::slice::from_ref(&key.to_string()))? > 0);
        }
        check_user_key(key)?;
        Ok(self.db.get(key.as_bytes())?.is_some())
    }

    async fn get_type(&self, key: &str) -> Result<Option<String>> {
        if let Some(v2) = &self.v2 {
            return v2.type_name(key);
        }
        check_user_key(key)?;
        match self.get(key).await? {
            Some(data) => Ok(Some(data.type_name().to_string())),
            None => Ok(None),
        }
    }
    
    async fn delete_multiple(&self, keys: &[String]) -> Result<usize> {
        if let Some(v2) = &self.v2 {
            return v2.delete_keys(keys).await;
        }
        // Check every key before acting on any, so that a request naming a
        // reserved key has no effect at all.
        for key in keys {
            check_user_key(key)?;
        }
        let mut batch = WriteBatch::default();
        let mut deleted = 0;
        
        for key in keys {
            if self.exists(key).await? {
                batch.delete(key.as_bytes());
                deleted += 1;
            }
        }
        
        if deleted > 0 {
            self.write(batch).await?;
        }
        
        Ok(deleted)
    }
    
    async fn backup(&self, name: Option<&str>) -> Result<String> {
        if let Some(name) = name {
            validate_backup_name(name)?;
        }
        let requested = name.map(str::to_string);
        let backup_dir = self.backup_dir.clone();
        let backups = self.backups.clone();
        let state = self.backup_state.clone();
        let db = self.db.clone();

        // A checkpoint flushes and links or copies files, so keep it off the
        // async worker threads.
        let result = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            // One backup at a time. RocksDB builds a checkpoint in
            // `<target>.tmp`, removing what it finds there first, so two
            // checkpoints to one name destroy each other's files, and a
            // check for the target followed by the checkpoint is a race.
            // Taken here and not in the async caller, so that a caller
            // that is cancelled cannot release it while the checkpoint is
            // still being written.
            let _one_at_a_time = backups.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            std::fs::create_dir_all(&backup_dir)?;
            let target = match requested {
                Some(name) => {
                    let target = backup_dir.join(&name);
                    if target.exists() {
                        return Err(DiskDBError::Command(format!("Backup '{}' already exists", name)));
                    }
                    target
                }
                None => unused_backup_name(&backup_dir),
            };
            // RocksDB's staging directory for this checkpoint.
            let mut staging = target.clone().into_os_string();
            staging.push(".tmp");
            // From here on it is a backup, and how it ends is counted.
            state.in_progress.fetch_add(1, Ordering::Relaxed);
            let made = Checkpoint::new(&db).and_then(|checkpoint| checkpoint.create_checkpoint(&target));
            state.in_progress.fetch_sub(1, Ordering::Relaxed);
            if let Err(e) = made {
                // Leave nothing half-written behind. The target itself only
                // appears, complete, by a rename at the very end.
                let _ = std::fs::remove_dir_all(PathBuf::from(staging));
                state.failed.fetch_add(1, Ordering::Relaxed);
                state.last_outcome.store(2, Ordering::Relaxed);
                return Err(e.into());
            }
            state.completed.fetch_add(1, Ordering::Relaxed);
            state.last_success.store(unix_millis() / 1000, Ordering::Relaxed);
            state.last_outcome.store(1, Ordering::Relaxed);
            Ok(target)
        })
        .await
        .map_err(|e| DiskDBError::Database(format!("Backup task failed: {}", e)))??;

        Ok(result.display().to_string())
    }

    async fn flush(&self) -> Result<()> {
        let db = self.db.clone();
        let state = self.sync_state.clone();
        // Both steps wait on the disk, so keep them off the async workers.
        tokio::task::spawn_blocking(move || -> Result<()> {
            // Clear the mark first: a write that lands during the sync sets
            // it again and is picked up by the background flusher.
            state.dirty.store(false, Ordering::SeqCst);
            let synced = {
                let _syncing = state.begin_sync();
                db.flush_wal(true)
            }
            .and_then(|()| db.flush());
            match synced {
                Ok(()) => state.last_sync_ms.store(unix_millis(), Ordering::Relaxed),
                Err(_) => state.dirty.store(true, Ordering::SeqCst),
            }
            Ok(synced?)
        })
        .await
        .map_err(|e| DiskDBError::Database(format!("Flush task failed: {}", e)))?
    }

    fn stats(&self) -> StorageStats {
        let wal_sync = (self.sync_mode == SyncMode::EverySec).then(|| WalSyncStats {
            last_sync_unix_ms: self.sync_state.last_sync_ms.load(Ordering::Relaxed),
            unsynced_writes: self.sync_state.dirty.load(Ordering::Relaxed),
            syncs: self.sync_state.syncs.load(Ordering::Relaxed),
            failures: self.sync_state.sync_failures.load(Ordering::Relaxed),
        });
        let backup = BackupStats {
            last_success_unix: self.backup_state.last_success.load(Ordering::Relaxed),
            last_ok: match self.backup_state.last_outcome.load(Ordering::Relaxed) {
                0 => None,
                outcome => Some(outcome == 1),
            },
            completed: self.backup_state.completed.load(Ordering::Relaxed),
            failed: self.backup_state.failed.load(Ordering::Relaxed),
            in_progress: self.backup_state.in_progress.load(Ordering::Relaxed) > 0,
        };
        let gauges = STORAGE_GAUGES
            .iter()
            .filter_map(|(name, property, help)| {
                self.rocksdb_property(property).map(|value| StorageGauge { name, help, value })
            })
            .collect();
        StorageStats {
            engine: "rocksdb",
            // The layout, which is what "storage format" means everywhere
            // else: a format-2 database stays one when its marker says
            // version 3 because it holds expiry times.
            storage_format: Some(if self.v2.is_some() { format::NEWEST_LAYOUT } else { 1 }),
            sync_mode: Some(self.sync_mode.as_str()),
            wal_sync,
            backup: Some(backup),
            gauges,
        }
    }

    async fn key_count(&self, now_ms: u64) -> Result<u64> {
        let db = self.db.clone();
        let format2 = self.v2.is_some();
        // A walk over every key: off the async worker threads.
        tokio::task::spawn_blocking(move || count_user_keys(&db, format2, now_ms))
            .await
            .map_err(|e| DiskDBError::Database(format!("Key count task failed: {}", e)))?
    }

    async fn key_page(&self, walk: crate::keyscan::KeyWalk) -> Result<crate::keyscan::KeyPage> {
        let db = self.db.clone();
        let format2 = self.v2.is_some();
        // A walk reads from disk: off the async worker threads.
        tokio::task::spawn_blocking(move || crate::storage::keywalk::walk_keys(&db, format2, &walk))
            .await
            .map_err(|e| DiskDBError::Database(format!("Key walk task failed: {}", e)))?
    }

    async fn set_strings(&self, pairs: Vec<(String, String)>) -> Result<()> {
        if let Some(v2) = &self.v2 {
            return v2.set_strings(&pairs, SystemClock.now_ms()).await;
        }
        // Check every key before acting on any, so that a request naming a
        // reserved key has no effect at all.
        for (key, _) in &pairs {
            check_user_key(key)?;
        }
        // One batch: all of the keys are set or none is. A key named more
        // than once gets its last value, since a later put wins.
        let mut batch = WriteBatch::default();
        for (key, value) in pairs {
            let serialized = bincode::serialize(&DataType::String(value))
                .map_err(|e| DiskDBError::Database(format!("Serialization error: {}", e)))?;
            batch.put(key.as_bytes(), serialized);
        }
        self.write(batch).await
    }

    fn command_engine(&self) -> Option<&dyn CommandEngine> {
        // A format-2 database runs its commands on its own engine. Format 1
        // has none: the executor's built-in code runs on `get` and `set`.
        match self.v2 {
            Some(_) => Some(self),
            None => None,
        }
    }

    async fn exists_multiple(&self, keys: &[String]) -> Result<usize> {
        if let Some(v2) = &self.v2 {
            return v2.count_existing(keys);
        }
        // Check every key before acting on any, so that a request naming a
        // reserved key has no effect at all.
        for key in keys {
            check_user_key(key)?;
        }
        let mut count = 0;
        for key in keys {
            if self.exists(key).await? {
                count += 1;
            }
        }
        Ok(count)
    }
}

/// The command engine of a format-2 database. The executor only ever calls
/// it when [`Storage::command_engine`] returned `Some`.
#[async_trait]
impl CommandEngine for RocksDBStorage {
    async fn execute(&self, request: Request, context: EngineContext<'_>) -> Result<Response> {
        let Some(v2) = &self.v2 else {
            return Err(DiskDBError::Database("This database has no command engine of its own".to_string()));
        };
        match request {
            // A backup is a checkpoint of the whole database, whatever
            // format its records are in.
            Request::Backup { name } => Ok(Response::String(Some(self.backup(name.as_deref()).await?))),
            request => v2.execute(request, context.clock.now_ms()).await,
        }
    }

    async fn expired_keys(&self, after: Option<Vec<u8>>, budget: usize, now_ms: u64) -> Result<ExpiredScan> {
        let Some(v2) = &self.v2 else {
            return Ok(ExpiredScan::default());
        };
        let db = v2.database();
        // A walk reads from disk: off the async worker threads.
        tokio::task::spawn_blocking(move || crate::storage::v2::expire::expired_keys(&db, after.as_deref(), budget, now_ms))
            .await
            .map_err(|e| DiskDBError::Database(format!("Expiry walk task failed: {}", e)))?
    }

    async fn remove_if_expired(&self, key: &str, now_ms: u64) -> Result<bool> {
        match &self.v2 {
            Some(v2) => v2.remove_if_expired(key, now_ms).await,
            None => Ok(false),
        }
    }

    fn expiry_generation(&self) -> u64 {
        self.v2.as_ref().map_or(0, |v2| v2.expiry_generation())
    }

    fn holds_expired(&self, key: &str, now_ms: u64) -> Result<bool> {
        match &self.v2 {
            Some(v2) => v2.holds_expired(key, now_ms),
            None => Ok(false),
        }
    }

    fn begin_transaction(&self, now_ms: u64) -> Option<Box<dyn EngineTransaction + '_>> {
        let v2 = self.v2.as_ref()?;
        Some(Box::new(crate::storage::v2::txn::V2Transaction::begin(v2, now_ms)))
    }
}

#[async_trait]
impl EngineTransaction for crate::storage::v2::txn::V2Transaction<'_> {
    fn execute(&mut self, request: Request) -> Result<Response> {
        crate::storage::v2::txn::V2Transaction::execute(self, request)
    }

    fn key_count(&mut self) -> Result<u64> {
        crate::storage::v2::txn::V2Transaction::key_count(self)
    }

    async fn commit(self: Box<Self>) -> Result<()> {
        crate::storage::v2::txn::V2Transaction::commit(*self).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe that tells an empty database from one made before the
    /// marker existed must find a key of any kind. Here the database is
    /// open with the format-2 options, its first keys look like the
    /// elements of many collections and are all removed again (one by one
    /// and by range, so that an iterator has to seek again inside RocksDB
    /// to get past them), and the only live key comes after them.
    #[test]
    fn the_emptiness_probe_sees_past_removed_keys_of_many_prefixes() {
        for (case, live) in [("a user key", &b"zebra"[..]), ("a key with a prefix", &[0, 1, 0, 0, 0, 0, 0, 0, 9, 9, 0, 7][..])] {
            let dir = tempfile::TempDir::new().unwrap();
            let options = StorageOptions { new_database_format: 2, ..StorageOptions::default() };
            assert!(options.format2.prefix_extractor && options.format2.memtable_prefix_bloom);
            let db = DB::open(&format2_database_options(&options), dir.path().join("db")).unwrap();
            // The live key is in the same table file as the keys that are
            // removed, and the last of those is removed by range: the key
            // after that tombstone has a prefix the file never saw, so an
            // iterator that is sent there without total-order seek skips
            // the file and the live key with it.
            db.put(live, b"data from before the marker").unwrap();
            for cid in 1..=121u64 {
                for item in 0..12u64 {
                    db.put(keys::element_key(cid, 0, &item.to_be_bytes()), b"x").unwrap();
                }
            }
            db.flush().unwrap();
            for cid in 1..=121u64 {
                if cid % 2 == 0 {
                    for item in 0..12u64 {
                        db.delete(keys::element_key(cid, 0, &item.to_be_bytes())).unwrap();
                    }
                } else {
                    let (from, to) = keys::collection_range(cid);
                    let mut batch = WriteBatch::default();
                    batch.delete_range(from, to);
                    db.write(batch).unwrap();
                }
                if cid == 60 {
                    db.flush().unwrap();
                }
            }
            // Unmarked data is format 1 whatever a new database would be.
            let marker = check_or_stamp_format(&db, 2).unwrap();
            assert_eq!(marker, FormatMarker::CURRENT, "{}: the probe missed the only live key", case);
        }
    }

    #[test]
    fn an_empty_database_is_stamped_with_the_format_asked_for() {
        for format in [1, 2] {
            let dir = tempfile::TempDir::new().unwrap();
            let options = StorageOptions { new_database_format: format, ..StorageOptions::default() };
            let db = DB::open(&format2_database_options(&options), dir.path().join("db")).unwrap();
            // Keys that existed once do not make a database non-empty.
            db.put(keys::element_key(3, 0, b"x"), b"x").unwrap();
            db.delete(keys::element_key(3, 0, b"x")).unwrap();
            let marker = check_or_stamp_format(&db, format).unwrap();
            assert_eq!(marker, FormatMarker::for_new_database(format));
        }
    }

    fn string(value: &str) -> DataType {
        DataType::String(value.to_string())
    }

    fn open_with(dir: &Path, sync_mode: SyncMode) -> RocksDBStorage {
        // An interval this long keeps the background sync out of the test.
        let options = StorageOptions { sync_mode, sync_interval: Duration::from_secs(3600), ..StorageOptions::default() };
        RocksDBStorage::with_options(dir, &options).unwrap()
    }

    /// While a write is in progress (here: for as long as the test holds
    /// the token, as a write does that the operating system holds back),
    /// other writes wait as pending futures and block no thread: a runtime
    /// with a single thread keeps running everything else. When the write
    /// ends, the writer thread applies them.
    #[test]
    fn writes_behind_a_write_in_progress_wait_without_blocking_a_thread() {
        for sync_mode in [SyncMode::EverySec, SyncMode::No] {
            let dir = tempfile::TempDir::new().unwrap();
            let storage = Arc::new(open_with(dir.path(), sync_mode));
            let probe = storage.wal_flusher_probe();
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                storage.set("before", string("1")).await.unwrap();
                assert_eq!(probe.queued_write_count(), 0, "an uncontended write is applied inline");

                let in_progress = storage.sync_state.write_token.lock().unwrap();
                let writes: Vec<_> = (0..8)
                    .map(|i| {
                        let storage = storage.clone();
                        tokio::spawn(async move { storage.set(&format!("queued:{}", i), string("v")).await })
                    })
                    .collect();
                // The only thread of the runtime is free: reads and timers
                // run, and the writes stay pending.
                for _ in 0..20 {
                    assert_eq!(storage.get("before").await.unwrap(), Some(string("1")));
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                assert_eq!(probe.queued_write_count(), 8, "{:?}", sync_mode);
                assert!(writes.iter().all(|write| !write.is_finished()), "a write overtook the one in progress");
                assert_eq!(storage.get("queued:0").await.unwrap(), None);

                drop(in_progress);
                for write in writes {
                    tokio::time::timeout(Duration::from_secs(60), write).await.unwrap().unwrap().unwrap();
                }
                for i in 0..8 {
                    assert_eq!(storage.get(&format!("queued:{}", i)).await.unwrap(), Some(string("v")));
                }
                // With nothing in progress, writes are inline again.
                assert_a_write_is_inline(&storage, &probe, "after").await;
            });
        }
    }

    /// With no sync in progress a write is applied inline, not queued. In
    /// `everysec` the background thread's own sync, once a second, may be
    /// in progress at the moment of any one write and queue it, so this
    /// asks for one inline write among several.
    async fn assert_a_write_is_inline(storage: &RocksDBStorage, probe: &WalFlusherProbe, key: &str) {
        for _ in 0..50 {
            let queued = probe.queued_write_count();
            storage.set(key, string("v")).await.unwrap();
            if probe.queued_write_count() == queued {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("every write to {} was queued although no sync was in progress", key);
    }

    /// While the WAL is being synced, a `write` system call to it waits for
    /// the sync, so a write that arrives then is given to the writer thread
    /// and never applied on the caller's own thread. It does not wait for
    /// the guard: it is the operating system that decides how long it
    /// takes.
    #[tokio::test]
    async fn writes_during_a_wal_sync_go_to_the_writer_thread() {
        for sync_mode in [SyncMode::EverySec, SyncMode::No] {
            let dir = tempfile::TempDir::new().unwrap();
            let storage = open_with(dir.path(), sync_mode);
            let probe = storage.wal_flusher_probe();

            let syncing = storage.sync_state.begin_sync();
            storage.set("during", string("1")).await.unwrap();
            storage.delete("during").await.unwrap();
            storage.set("during", string("2")).await.unwrap();
            assert_eq!(probe.queued_write_count(), 3, "{:?}", sync_mode);
            assert_eq!(storage.get("during").await.unwrap(), Some(string("2")));

            // Two syncs at once (the background one and `flush`): writes
            // stay off the caller's thread until both are over.
            let second = storage.sync_state.begin_sync();
            drop(syncing);
            storage.set("during", string("3")).await.unwrap();
            assert_eq!(probe.queued_write_count(), 4);
            drop(second);

            assert_a_write_is_inline(&storage, &probe, "after").await;
            storage.flush().await.unwrap();
            assert_a_write_is_inline(&storage, &probe, "after-flush").await;
        }
    }

    /// The sync waits for a write that is being applied inline, so the two
    /// never overlap on an async worker thread.
    #[test]
    fn a_wal_sync_waits_for_the_inline_write_in_progress() {
        let state = Arc::new(SyncState::default());
        state.inline_write.store(true, Ordering::SeqCst);
        let (started, has_started) = mpsc::channel();
        let syncer = {
            let state = state.clone();
            std::thread::spawn(move || {
                started.send(()).unwrap();
                let guard = state.begin_sync();
                assert!(!state.inline_write.load(Ordering::SeqCst), "the sync began during an inline write");
                drop(guard);
            })
        };
        has_started.recv().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!syncer.is_finished(), "the sync did not wait for the inline write");
        assert_eq!(state.syncing.load(Ordering::SeqCst), 1, "new writes are already kept off the caller's thread");
        state.inline_write.store(false, Ordering::SeqCst);
        syncer.join().unwrap();
        assert_eq!(state.syncing.load(Ordering::SeqCst), 0);
    }

    /// The writer thread holds a reference to the database; dropping the
    /// storage joins it, so the directory can be opened again at once, and
    /// what it wrote is there. `always` has no writer thread.
    #[tokio::test]
    async fn the_writer_thread_ends_with_the_storage() {
        for sync_mode in [SyncMode::EverySec, SyncMode::No, SyncMode::Always] {
            let dir = tempfile::TempDir::new().unwrap();
            for round in 0..5 {
                let storage = open_with(dir.path(), sync_mode);
                assert_eq!(storage._writer.is_some(), sync_mode != SyncMode::Always);
                if round > 0 {
                    assert_eq!(storage.get("k").await.unwrap(), Some(string(&(round - 1).to_string())), "{:?}", sync_mode);
                }
                let syncing = storage.sync_state.begin_sync();
                storage.set("k", string(&round.to_string())).await.unwrap();
                drop(syncing);
                drop(storage);
            }
        }
    }
}

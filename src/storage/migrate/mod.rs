//! Converting a database from one storage format to the other, in either
//! direction, and checking a database without changing it.
//!
//! A migration never works in place. It reads the source database through
//! a read-only handle, builds a new database beside it, verifies the new
//! one against the source, and only then swaps the two directories. The
//! source is kept, under a new name, as the backup.
//!
//! # Model
//!
//! A database is a sequence of keys in ascending byte order; each key has a
//! type, perhaps an expiry time, and elements. Each format has a reader
//! ([`FormatReader`]) that pushes keys and elements into an [`ExportSink`],
//! one element at a time, and a writer ([`FormatWriter`]) that is such a
//! sink. Other sinks compute the content digest
//! ([`DigestSink`](digest::DigestSink)) and find the keys the target format
//! cannot hold ([`RefusalChecker`](refuse::RefusalChecker)).
//!
//! # Procedure ([`migrate`])
//!
//! 1. Take the lock a running server holds on the source, and open the
//!    source read-only. A database in use is refused here, untouched.
//! 2. First pass over the source: its digest, and every key that cannot be
//!    migrated. If there is such a key the migration stops with the list;
//!    nothing has been written. `check_only` stops here in any case.
//! 3. Create `<path>.migrating` with a sentinel file, open a new database
//!    in it and stamp it with a marker no binary accepts.
//! 4. Second pass over the source, into the writer of the target format.
//! 5. Reopen the destination read-only and read all of it back with the
//!    target format's reader. Its digest must equal the source's, and a
//!    format-2 destination must pass the consistency checker.
//! 6. Stamp the real marker, flush, close, remove the sentinel.
//! 7. Rename `<path>` to `<path>.pre-migration-v<n>-<seconds>` and
//!    `<path>.migrating` to `<path>`, syncing the parent directory after
//!    each.
//!
//! A failure before step 7 removes the destination and leaves the source
//! as it was. An interruption (a crash, a kill) leaves a state that
//! [`migrate`] with `resume` set recognises: see [`swap`].
//!
//! # Memory
//!
//! Reading format 2 and writing format 2 take memory that does not grow
//! with the size of a collection. Format 1 stores a collection as one
//! value, so reading it holds that value once (RocksDB's copy, not a second
//! one), and writing it builds that value in one buffer. The buffer is
//! bounded by `max_v1_value_bytes`: a key that would pass it is refused in
//! step 2.

pub mod digest;
pub mod refuse;
pub mod swap;
pub mod sys;
pub mod v1_reader;
pub mod v1_writer;
pub mod v2_reader;
pub mod v2_writer;

use crate::error::{DiskDBError, Result};
use crate::storage::format::{FormatMarker, FORMAT_MARKER_KEY, MAX_SUPPORTED_FORMAT_VERSION};
use crate::storage::rocksdb_storage::{format2_prefix_extractor, format2_table_settings, Format2Tuning};
use crate::storage::v2::check;
use crate::storage::v2::{V2Options, DEFAULT_INLINE_MAX_BYTES, DEFAULT_INLINE_MAX_ENTRIES};
use digest::{DigestSink, MigrationDigest, TypeCounts};
use refuse::{Refusal, RefusalChecker};
use rocksdb::{BlockBasedOptions, Cache, DBCompressionType, Options, WriteOptions, DB};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use swap::Leftover;
use sys::{DatabaseLock, LockOutcome};

pub use crate::storage::v2::header::ValueType;
pub use swap::unfinished_migration;
pub use v1_writer::DEFAULT_MAX_V1_VALUE_BYTES;

/// What a reader says about a key before it delivers the key's elements.
#[derive(Debug, Clone, Copy)]
pub struct KeyInfo<'a> {
    pub key: &'a [u8],
    pub value_type: ValueType,
    /// Absolute expiry time in milliseconds since the Unix epoch.
    pub expiry_ms: Option<u64>,
    /// Exactly the number of [`ExportSink::element`] calls that follow.
    pub len: u64,
    /// Streams only: every ID is in canonical form and greater than the
    /// one before it.
    pub stream_strict: bool,
}

/// One element of a key.
#[derive(Debug, Clone, Copy)]
pub enum Element<'a> {
    /// The value of a string, or the text of a JSON document: exactly one
    /// per key.
    Scalar(&'a [u8]),
    /// List items arrive head first.
    ListItem(&'a [u8]),
    /// Set members arrive in any order.
    SetMember(&'a [u8]),
    /// Hash fields arrive in any order.
    HashField { field: &'a [u8], value: &'a [u8] },
    /// Sorted-set members arrive in any order.
    ZsetMember { member: &'a [u8], score: f64 },
    /// Stream entries arrive in stored order, and an entry's fields in
    /// their stored order, which is data: a field may be there twice.
    StreamEntry { id: &'a [u8], fields: &'a [(&'a [u8], &'a [u8])] },
}

/// Why a reader cannot export a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The record does not decode.
    Corrupt(String),
    /// A record in the reserved namespace that the format does not define.
    ReservedKey,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Corrupt(reason) => write!(f, "the record does not decode: {}", reason),
            Problem::ReservedKey => write!(f, "a record in the reserved namespace that is not one of DiskDB's own"),
        }
    }
}

/// Receives a database, key by key and element by element.
pub trait ExportSink {
    fn begin_key(&mut self, info: &KeyInfo<'_>) -> Result<()>;
    fn element(&mut self, element: &Element<'_>) -> Result<()>;
    fn end_key(&mut self) -> Result<()>;

    /// A record the reader cannot export; nothing else is delivered for
    /// it. Returning an error ends the export, which is what a sink does
    /// unless it has a use for the report.
    fn problem(&mut self, key: &[u8], problem: &Problem) -> Result<()> {
        Err(DiskDBError::Database(format!("Cannot read key {}: {}", show_key(key), problem)))
    }
}

/// Reads a database in one storage format.
pub trait FormatReader {
    fn format_version(&self) -> u32;
    /// Push every live key, in ascending key order, into `sink`.
    fn export(&self, sink: &mut dyn ExportSink) -> Result<()>;
}

/// Writes a database in one storage format.
pub trait FormatWriter: ExportSink {
    fn format_version(&self) -> u32;
    /// Write out everything received. The storage format marker is not the
    /// writer's to write.
    fn finish(&mut self) -> Result<()>;
}

/// A key as text for a message: a quoted string if it is UTF-8, else a
/// quoted byte string.
pub fn show_key(key: &[u8]) -> String {
    match std::str::from_utf8(key) {
        Ok(text) => format!("{:?}", text),
        Err(_) => format!("b\"{}\"", key.escape_ascii()),
    }
}

/// Passes everything it receives to several sinks, in order.
pub struct Tee<'a> {
    sinks: Vec<&'a mut dyn ExportSink>,
}

impl<'a> Tee<'a> {
    pub fn new(sinks: Vec<&'a mut dyn ExportSink>) -> Tee<'a> {
        Tee { sinks }
    }
}

impl ExportSink for Tee<'_> {
    fn begin_key(&mut self, info: &KeyInfo<'_>) -> Result<()> {
        self.sinks.iter_mut().try_for_each(|sink| sink.begin_key(info))
    }

    fn element(&mut self, element: &Element<'_>) -> Result<()> {
        self.sinks.iter_mut().try_for_each(|sink| sink.element(element))
    }

    fn end_key(&mut self) -> Result<()> {
        self.sinks.iter_mut().try_for_each(|sink| sink.end_key())
    }

    fn problem(&mut self, key: &[u8], problem: &Problem) -> Result<()> {
        self.sinks.iter_mut().try_for_each(|sink| sink.problem(key, problem))
    }
}

/// A [`Tee`] of the sinks named.
macro_rules! tee {
    ($first:expr $(, $rest:expr)* $(,)?) => {
        &mut Tee::new(vec![$first as &mut dyn ExportSink $(, $rest as &mut dyn ExportSink)*])
    };
}

/// Counts what passes and, at a low rate, says so on standard error.
struct Progress {
    phase: &'static str,
    enabled: bool,
    started: Instant,
    last_report: Instant,
    keys: u64,
    elements: u64,
    events: u32,
}

/// Seconds between two progress lines.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

impl Progress {
    fn new(phase: &'static str, enabled: bool) -> Progress {
        let now = Instant::now();
        Progress { phase, enabled, started: now, last_report: now, keys: 0, elements: 0, events: 0 }
    }

    fn tick(&mut self) {
        self.events = self.events.wrapping_add(1);
        // Reading the clock for every element would be most of the work.
        if !self.enabled || !self.events.is_multiple_of(4096) {
            return;
        }
        let now = Instant::now();
        if now.duration_since(self.last_report) >= PROGRESS_INTERVAL {
            self.last_report = now;
            eprintln!(
                "diskdb: {}: {} keys, {} elements, {} s",
                self.phase,
                self.keys,
                self.elements,
                now.duration_since(self.started).as_secs()
            );
        }
    }
}

impl ExportSink for Progress {
    fn begin_key(&mut self, _info: &KeyInfo<'_>) -> Result<()> {
        self.keys += 1;
        self.tick();
        Ok(())
    }

    fn element(&mut self, _element: &Element<'_>) -> Result<()> {
        self.elements += 1;
        self.tick();
        Ok(())
    }

    fn end_key(&mut self) -> Result<()> {
        Ok(())
    }

    fn problem(&mut self, _key: &[u8], _problem: &Problem) -> Result<()> {
        Ok(())
    }
}

/// A point of the procedure at which a test may stop a migration as a
/// crash would: everything done so far stays on disk and nothing is
/// cleaned up.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// `<path>.migrating` exists and holds only the sentinel.
    DestinationCreated,
    /// The destination database exists and carries the in-progress marker.
    Stamped,
    /// All data is written and flushed; nothing is verified.
    Copied,
    /// The destination is verified; it still carries the in-progress marker.
    Verified,
    /// The destination carries its real marker; the sentinel is still there.
    Finalized,
    /// The sentinel is gone: the destination is complete, the source is
    /// still in place.
    SentinelRemoved,
    /// The source has been renamed away; the destination is not yet in
    /// its place.
    SourceRenamed,
}

/// Faults a test may inject.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestHook {
    /// Return an error right after this step, leaving everything as it is.
    StopAfter(Step),
    /// After the copy and before the verification, add a key to the
    /// destination that the source does not have.
    TamperWithDestination,
}

/// How to run [`migrate`].
#[derive(Debug, Clone)]
pub struct MigrateOptions {
    /// The storage format to convert to: 1 or 2.
    pub target_format: u32,
    /// Only read the source: report its digest and whether it can be
    /// migrated. Nothing is created.
    pub check_only: bool,
    /// Do not start a migration: finish, or clean up after, one that was
    /// interrupted. `target_format` is not used.
    pub resume: bool,
    /// To format 1: the largest value, in bytes, a key may have as one
    /// format-1 value. A key that would be larger is refused.
    pub max_v1_value_bytes: u64,
    /// To format 2: a collection with more entries than this is written
    /// as one record per entry. The engine's default unless changed.
    pub inline_max_entries: usize,
    /// To format 2: a collection whose inline header record would be
    /// longer than this many bytes is written as one record per entry.
    pub inline_max_bytes: usize,
    /// Skip the check that the filesystem has room for the new copy.
    pub skip_space_check: bool,
    /// Report progress on standard error every few seconds.
    pub progress: bool,
    #[doc(hidden)]
    pub test_hook: Option<TestHook>,
}

impl MigrateOptions {
    /// The default options for a migration to `target_format`.
    pub fn to(target_format: u32) -> MigrateOptions {
        MigrateOptions {
            target_format,
            check_only: false,
            resume: false,
            max_v1_value_bytes: DEFAULT_MAX_V1_VALUE_BYTES,
            inline_max_entries: DEFAULT_INLINE_MAX_ENTRIES,
            inline_max_bytes: DEFAULT_INLINE_MAX_BYTES,
            skip_space_check: false,
            progress: false,
            test_hook: None,
        }
    }

    /// Options that resume an interrupted migration.
    pub fn resume() -> MigrateOptions {
        MigrateOptions { resume: true, ..MigrateOptions::to(0) }
    }
}

/// How a call to [`migrate`] ended, when it did not end with an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationStatus {
    /// The database is now in the target format.
    Migrated,
    /// An interrupted migration was completed: the database is now in the
    /// target format.
    Resumed,
    /// `check_only`: the source was read in full and can be migrated.
    CheckPassed,
    /// Some keys cannot be migrated; they are in
    /// [`MigrationReport::refusals`]. Nothing was written.
    Refused,
    /// The source is a format-2 database that fails the consistency
    /// checker; the problems are in [`MigrationReport::source_problems`].
    /// Nothing was written.
    SourceDamaged,
    /// The database is already in the target format. Nothing was done.
    AlreadyInFormat,
    /// `resume`: the leftover of an interrupted migration was removed.
    /// The database is as it was before that migration began.
    CleanedUp,
    /// `resume`: there was nothing to resume.
    NothingToResume,
}

impl MigrationStatus {
    /// False for the outcomes in which the migration that was asked for
    /// could not be done.
    pub fn is_success(self) -> bool {
        !matches!(self, MigrationStatus::Refused | MigrationStatus::SourceDamaged)
    }
}

/// What [`migrate`] did.
#[derive(Debug, Clone)]
pub struct MigrationReport {
    pub status: MigrationStatus,
    /// The database's path.
    pub database: PathBuf,
    /// The layout the source was read as (1 or 2), if it was read.
    pub source_format: Option<u32>,
    /// The format converted to, or asked for.
    pub target_format: u32,
    /// The content digest of the source (and so of the destination).
    pub digest: MigrationDigest,
    /// Keys by type.
    pub types: TypeCounts,
    /// Keys that cannot be migrated, in ascending key order.
    pub refusals: Vec<Refusal>,
    /// What the consistency checker found in a format-2 source.
    pub source_problems: Vec<String>,
    /// Where the source database was kept.
    pub backup: Option<PathBuf>,
    /// Things the user should know that did not stop the migration.
    pub warnings: Vec<String>,
    pub elapsed: Duration,
}

impl MigrationReport {
    fn new(path: &Path, target_format: u32, status: MigrationStatus) -> MigrationReport {
        MigrationReport {
            status,
            database: path.to_path_buf(),
            source_format: None,
            target_format,
            digest: MigrationDigest::default(),
            types: TypeCounts::default(),
            refusals: Vec::new(),
            source_problems: Vec::new(),
            backup: None,
            warnings: Vec::new(),
            elapsed: Duration::ZERO,
        }
    }
}

impl fmt::Display for MigrationReport {
    /// The summary the command-line tool prints on standard error. The
    /// refusals themselves are not part of it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.database.display();
        for warning in &self.warnings {
            writeln!(f, "warning: {}", warning)?;
        }
        match self.status {
            MigrationStatus::Migrated | MigrationStatus::Resumed => {
                let what = if self.status == MigrationStatus::Resumed { "Resumed and finished" } else { "Migrated" };
                match self.source_format {
                    Some(source) => {
                        writeln!(f, "{} {} from storage format {} to storage format {}.", what, path, source, self.target_format)?
                    }
                    None => writeln!(f, "{} the migration of {} to storage format {}.", what, path, self.target_format)?,
                }
                if self.digest.keys > 0 || self.source_format.is_some() {
                    writeln!(f, "Keys: {} ({}).", self.digest.keys, self.types)?;
                    writeln!(f, "Elements: {}. Content digest: {:016x}{:016x}.", self.digest.elements, self.digest.sum, self.digest.xor)?;
                }
                match &self.backup {
                    Some(backup) => writeln!(
                        f,
                        "The previous database was kept at {}. Nothing deletes it; remove it when you no longer need it.",
                        backup.display()
                    )?,
                    None => writeln!(f, "The previous database was kept beside it, as {}.pre-migration-*.", path)?,
                }
            }
            MigrationStatus::CheckPassed => {
                writeln!(
                    f,
                    "{} (storage format {}) can be migrated to storage format {}. Nothing was changed.",
                    path,
                    self.source_format.unwrap_or(0),
                    self.target_format
                )?;
                writeln!(f, "Keys: {} ({}).", self.digest.keys, self.types)?;
                writeln!(f, "Elements: {}. Content digest: {:016x}{:016x}.", self.digest.elements, self.digest.sum, self.digest.xor)?;
            }
            MigrationStatus::Refused => {
                writeln!(
                    f,
                    "{} cannot be migrated to storage format {}: {} key(s) cannot be carried over (listed on standard output, one per line: key, tab, reason). Nothing was changed.",
                    path, self.target_format, self.refusals.len()
                )?;
            }
            MigrationStatus::SourceDamaged => {
                writeln!(
                    f,
                    "{} fails the storage format 2 consistency check ({} problems, listed on standard output) and was not migrated. Nothing was changed.",
                    path,
                    self.source_problems.len()
                )?;
            }
            MigrationStatus::AlreadyInFormat => {
                writeln!(f, "{} is already in storage format {}. Nothing was done.", path, self.target_format)?;
            }
            MigrationStatus::CleanedUp => {
                writeln!(
                    f,
                    "Removed the unfinished copy left by an interrupted migration. {} is unchanged; run the migration again to convert it.",
                    path
                )?;
            }
            MigrationStatus::NothingToResume => {
                writeln!(f, "No unfinished migration of {} was found. Nothing was done.", path)?;
            }
        }
        Ok(())
    }
}

/// What [`check_database`] found.
#[derive(Debug, Clone)]
pub struct CheckOutcome {
    /// The storage format marker, if the database has one.
    pub marker: Option<FormatMarker>,
    /// The layout the database was read as: 1 or 2.
    pub format: u32,
    pub digest: MigrationDigest,
    pub types: TypeCounts,
    /// Everything wrong with the database. Empty for a sound one.
    pub problems: Vec<String>,
}

impl CheckOutcome {
    pub fn is_clean(&self) -> bool {
        self.problems.is_empty()
    }
}

fn error(message: String) -> DiskDBError {
    DiskDBError::Database(message)
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Size of the block cache a migration reads and writes through.
const CACHE_BYTES: usize = 64 * 1024 * 1024;

thread_local! {
    /// One block cache for every database a migration opens on this
    /// thread, so that its memory does not add up per database.
    static BLOCK_CACHE: Cache = Cache::new_lru_cache(CACHE_BYTES);
}

/// The options a source is opened with. Read-only: nothing here matters to
/// what is on disk.
fn source_options() -> Options {
    let mut options = Options::default();
    let mut table = BlockBasedOptions::default();
    BLOCK_CACHE.with(|cache| table.set_block_cache(cache));
    // Index and filter blocks count against the cache too, so that the
    // memory of a migration does not follow the size of the database.
    table.set_cache_index_and_filter_blocks(true);
    options.set_block_based_table_factory(&table);
    options
}

/// The options a destination of storage format `target` is created with:
/// the table settings the server uses, so that the files are what the
/// server would have written.
///
/// For format 2 that includes what the default [`Format2Tuning`] puts into
/// a table file: the prefix extractor, so that every file of the new copy
/// has a prefix filter entry per collection from the start. The memtable
/// filters of those settings are left out: they speed up reads of a
/// memtable, a migration only writes, and nothing of them reaches a file.
/// A format-1 destination is created exactly as before.
fn destination_options(target: u32) -> Options {
    let mut options = Options::default();
    options.set_compression_type(DBCompressionType::Lz4);
    options.increase_parallelism(num_cpus::get().clamp(1, 64) as i32);
    let mut table = BlockBasedOptions::default();
    table.set_bloom_filter(10.0, false);
    if target == 2 {
        format2_table_settings(&Format2Tuning::default(), &mut table);
    }
    BLOCK_CACHE.with(|cache| table.set_block_cache(cache));
    // Index and filter blocks count against the cache too, so that the
    // memory of a migration does not follow the size of the database.
    table.set_cache_index_and_filter_blocks(true);
    options.set_block_based_table_factory(&table);
    if target == 2 {
        format2_prefix_extractor(&Format2Tuning::default(), &mut options);
    }
    options
}

/// A source database: locked against a server, open read-only.
struct Source {
    db: DB,
    marker: Option<FormatMarker>,
    /// 1 or 2.
    layout: u32,
    // Dropped after `db`.
    _lock: DatabaseLock,
}

/// Lock the database at `path` and open it read-only.
fn open_source(path: &Path, warnings: &mut Vec<String>) -> Result<Source> {
    if !path.is_dir() {
        return Err(error(format!("No database at {}: not a directory", path.display())));
    }
    if !path.join("CURRENT").is_file() {
        return Err(error(format!("No database at {}: the directory is not a DiskDB database", path.display())));
    }
    let lock = match sys::lock_database(path) {
        Ok(LockOutcome::Locked(lock)) => lock,
        Ok(LockOutcome::InUse) => {
            return Err(error(format!(
                "The database at {} is in use by another process (a running server?). Stop it and try again. Nothing was changed.",
                path.display()
            )))
        }
        Ok(LockOutcome::Unavailable(lock, why)) => {
            warnings.push(format!(
                "could not lock the database ({}); make sure no server is using {} until this has finished",
                why,
                path.display()
            ));
            lock
        }
        Err(e) => return Err(error(format!("Cannot lock the database at {}: {}", path.display(), e))),
    };
    let db = DB::open_for_read_only(&source_options(), path, false)
        .map_err(|e| error(format!("Cannot open the database at {} read-only: {}", path.display(), e)))?;
    let marker = match db.get_pinned(FORMAT_MARKER_KEY)? {
        Some(bytes) => Some(FormatMarker::decode(&bytes)?),
        None => None,
    };
    let layout = match marker {
        // No marker: data from before the marker existed, which is format 1.
        None => 1,
        Some(marker) if marker.min_reader_version == u32::MAX => {
            return Err(error(format!(
                "{} is the unfinished destination of a migration, not a database",
                path.display()
            )))
        }
        Some(marker) => {
            marker.check_supported()?;
            if marker.format_version > MAX_SUPPORTED_FORMAT_VERSION {
                return Err(error(format!(
                    "The database at {} is at {}, written by a newer DiskDB; this binary migrates only between storage formats 1 and {}",
                    path.display(),
                    marker,
                    MAX_SUPPORTED_FORMAT_VERSION
                )));
            }
            if marker.min_reader_version >= 2 {
                2
            } else {
                1
            }
        }
    };
    Ok(Source { db, marker, layout, _lock: lock })
}

/// Run the reader of `layout` over `db`.
fn export(db: &DB, layout: u32, now_ms: u64, sink: &mut dyn ExportSink) -> Result<()> {
    use v1_reader::V1Reader;
    use v2_reader::V2Reader;
    match layout {
        1 => V1Reader::new(db).export(sink),
        _ => V2Reader::new(db, now_ms).export(sink),
    }
}

fn digest_mismatch(what: &str, source: &DigestSink, other: &DigestSink) -> DiskDBError {
    error(format!(
        "{}: the source holds {} ({}) and the new copy holds {} ({}). The new copy was removed and the database is unchanged.",
        what,
        source.digest(),
        source.types(),
        other.digest(),
        other.types()
    ))
}

/// Convert the database at `path` to another storage format, or (with
/// [`MigrateOptions::check_only`]) find out whether that can be done, or
/// (with [`MigrateOptions::resume`]) deal with an interrupted migration.
///
/// No server, and no other handle in this process, may have the database
/// open. A database in use by another process is detected and refused; one
/// open in this process is not (see [`sys`]).
///
/// `Ok` carries a report whose [`status`](MigrationReport::status) says
/// what happened; a refusal to migrate is such a report, not an error. On
/// `Err`, the database at `path` is as it was, unless the message says that
/// the migration must be resumed.
pub fn migrate(path: &Path, options: &MigrateOptions) -> Result<MigrationReport> {
    let started = Instant::now();
    let mut report = if options.resume { resume(path, options) } else { run(path, options) }?;
    report.elapsed = started.elapsed();
    Ok(report)
}

fn run(path: &Path, options: &MigrateOptions) -> Result<MigrationReport> {
    let target = options.target_format;
    if !matches!(target, 1 | 2) {
        return Err(DiskDBError::Config(format!("Invalid target storage format {}: expected 1 or 2", target)));
    }
    let migrating = swap::migrating_path(path);
    let parent = swap::parent_of(path);
    let mut report = MigrationReport::new(path, target, MigrationStatus::Migrated);

    // What an earlier migration may have left. Looked at before anything
    // else, because the database directory itself may be missing.
    let leftover = swap::inspect(&migrating);
    match &leftover {
        Leftover::Absent | Leftover::Incomplete => {}
        Leftover::Complete(_) if options.check_only && path.is_dir() => {}
        Leftover::Unrecognised(_) if options.check_only => {}
        Leftover::Complete(marker) => {
            return Err(error(format!(
                "An earlier migration left a complete copy ({}) at {} that was not put in place. Run `diskdb migrate --resume` to finish it. Nothing was changed.",
                marker,
                migrating.display()
            )))
        }
        Leftover::Unrecognised(why) => {
            return Err(error(format!(
                "{} is in the way and is not something a migration left ({}). Move it away and try again. Nothing was changed.",
                migrating.display(),
                why
            )))
        }
    }

    let source = open_source(path, &mut report.warnings)?;
    report.source_format = Some(source.layout);
    if source.layout == target {
        report.status = MigrationStatus::AlreadyInFormat;
        return Ok(report);
    }
    // One clock reading for every pass, so that a key cannot expire
    // between two of them.
    let now = now_ms();

    // First pass: the digest of the source, and everything that cannot be
    // migrated. Nothing is written before this has finished.
    let mut source_digest = DigestSink::new();
    let mut checker = RefusalChecker::new(target, options.max_v1_value_bytes);
    let mut progress = Progress::new("checking the source", options.progress);
    export(&source.db, source.layout, now, tee!(&mut checker, &mut source_digest, &mut progress))?;
    report.digest = source_digest.digest();
    report.types = source_digest.types();
    report.refusals = checker.into_refusals();
    if !report.refusals.is_empty() {
        report.status = MigrationStatus::Refused;
        return Ok(report);
    }
    if source.layout == 2 {
        let checked = check::verify(&source.db)?;
        if !checked.is_clean() {
            report.source_problems = checked.problems;
            report.status = MigrationStatus::SourceDamaged;
            return Ok(report);
        }
    }
    if options.check_only {
        report.status = MigrationStatus::CheckPassed;
        return Ok(report);
    }

    if !options.skip_space_check {
        // The new copy is about as large as the old one (smaller for most
        // data, up to a few times larger for sorted sets going to format
        // 2). Refuse only when there is clearly no room.
        let needed = swap::dir_size(path);
        if let Some(available) = sys::available_bytes(&parent) {
            if available < needed {
                return Err(error(format!(
                    "Not enough free space for the new copy: the database is {} bytes and {} has {} bytes available. \
                     Free some space, or pass --no-space-check to try anyway. Nothing was changed.",
                    needed,
                    parent.display(),
                    available
                )));
            }
        }
    }

    // Build the destination.
    if leftover == Leftover::Incomplete {
        report.warnings.push(format!(
            "removed the unfinished copy an interrupted migration left at {}",
            migrating.display()
        ));
        std::fs::remove_dir_all(&migrating)?;
    }
    std::fs::create_dir(&migrating)
        .map_err(|e| error(format!("Cannot create {}: {}. Nothing was changed.", migrating.display(), e)))?;
    let mut stopped = false;
    let built = build(&source, &migrating, &parent, options, now, &source_digest, &mut stopped);
    if let Err(e) = built {
        if !stopped {
            // The source was only ever read. Take the half-made copy away.
            let _ = std::fs::remove_dir_all(&migrating);
            let _ = swap::sync_dir(&parent);
        }
        return Err(e);
    }

    // Swap. From here on the destination is complete, and an interruption
    // is finished by `resume`.
    let source_layout = source.layout;
    let Source { db, _lock: lock, .. } = source;
    drop(db);
    let backup = swap::backup_path(path, source_layout);
    let finish_later = |e: DiskDBError| {
        error(format!("{}. The new copy is complete: run `diskdb migrate --resume` to put it in place.", e))
    };
    swap::rename_durably(path, &backup, &parent).map_err(finish_later)?;
    if options.test_hook == Some(TestHook::StopAfter(Step::SourceRenamed)) {
        return Err(stop(Step::SourceRenamed));
    }
    swap::rename_durably(&migrating, path, &parent).map_err(finish_later)?;
    drop(lock);
    report.backup = Some(backup);
    Ok(report)
}

fn stop(step: Step) -> DiskDBError {
    error(format!("Stopped by a test hook after step {:?}", step))
}

/// Steps 3 to 6: create, fill, verify and finalize the destination.
/// `stopped` is set when a test hook ended the build, in which case
/// nothing must be cleaned up.
fn build(
    source: &Source,
    migrating: &Path,
    parent: &Path,
    options: &MigrateOptions,
    now: u64,
    source_digest: &DigestSink,
    stopped: &mut bool,
) -> Result<()> {
    let target = options.target_format;
    let mut hook = |step: Step| -> Result<()> {
        if options.test_hook == Some(TestHook::StopAfter(step)) {
            *stopped = true;
            return Err(stop(step));
        }
        Ok(())
    };
    let mut synced = WriteOptions::default();
    synced.set_sync(true);

    std::fs::write(
        migrating.join(swap::SENTINEL),
        format!(
            "DiskDB is building this directory: a migration from storage format {} to storage format {}.\n\
             While this file exists the directory is incomplete and must not be used.\n",
            source.layout, target
        ),
    )?;
    swap::sync_dir(migrating)?;
    swap::sync_dir(parent)?;
    hook(Step::DestinationCreated)?;

    let mut create = destination_options(target);
    create.create_if_missing(true);
    create.set_error_if_exists(true);
    let destination = DB::open(&create, migrating)?;
    destination.put_opt(FORMAT_MARKER_KEY, swap::in_progress_marker(target).encode(), &synced)?;
    hook(Step::Stamped)?;

    // Second pass over the source, into the writer.
    let mut copy_digest = DigestSink::new();
    let mut progress = Progress::new("copying", options.progress);
    if target == 1 {
        let mut writer = v1_writer::V1Writer::new(&destination, options.max_v1_value_bytes);
        export(&source.db, source.layout, now, tee!(&mut writer, &mut copy_digest, &mut progress))?;
        FormatWriter::finish(&mut writer)?;
    } else {
        let thresholds =
            V2Options { inline_max_entries: options.inline_max_entries, inline_max_bytes: options.inline_max_bytes };
        let mut writer = v2_writer::V2Writer::new(&destination, thresholds);
        export(&source.db, source.layout, now, tee!(&mut writer, &mut copy_digest, &mut progress))?;
        FormatWriter::finish(&mut writer)?;
    }
    if copy_digest.digest() != source_digest.digest() {
        return Err(digest_mismatch("The source did not read the same twice", source_digest, &copy_digest));
    }
    if options.test_hook == Some(TestHook::TamperWithDestination) {
        // A string that the source does not have, in the target's layout.
        let value: &[u8] = if target == 1 { b"\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00x" } else { b"\x10\x00x" };
        destination.put(b"tampered", value)?;
        destination.flush()?;
    }
    drop(destination);
    hook(Step::Copied)?;

    // Read the destination back, from disk, with the target's reader.
    let reopened = DB::open_for_read_only(&source_options(), migrating, false)?;
    let mut read_back = DigestSink::new();
    let mut progress = Progress::new("verifying the new copy", options.progress);
    export(&reopened, target, now, tee!(&mut read_back, &mut progress))?;
    if read_back.digest() != source_digest.digest() || read_back.types() != source_digest.types() {
        return Err(digest_mismatch("The new copy does not hold what the source holds", source_digest, &read_back));
    }
    if target == 2 {
        let checked = check::verify(&reopened)?;
        if !checked.is_clean() {
            return Err(error(format!(
                "The new copy fails the consistency check ({} problems; first: {}). It was removed and the database is unchanged.",
                checked.problems.len(),
                checked.problems[0]
            )));
        }
    }
    drop(reopened);
    hook(Step::Verified)?;

    // The real marker, durably, and everything out of the memtable.
    let destination = DB::open(&destination_options(target), migrating)?;
    destination.put_opt(FORMAT_MARKER_KEY, FormatMarker::for_new_database(target).encode(), &synced)?;
    destination.flush()?;
    drop(destination);
    hook(Step::Finalized)?;

    std::fs::remove_file(migrating.join(swap::SENTINEL))?;
    swap::sync_dir(migrating)?;
    hook(Step::SentinelRemoved)?;
    Ok(())
}

/// Deal with what an interrupted migration left.
fn resume(path: &Path, options: &MigrateOptions) -> Result<MigrationReport> {
    let migrating = swap::migrating_path(path);
    let parent = swap::parent_of(path);
    let mut report = MigrationReport::new(path, options.target_format, MigrationStatus::NothingToResume);
    let backups = || {
        let found = swap::backups_of(path);
        match found.last() {
            Some(last) => format!("The database that was being migrated is at {}.", last.display()),
            None => "No copy of the database that was being migrated was found beside it.".to_string(),
        }
    };
    match (swap::inspect(&migrating), path.exists()) {
        (Leftover::Absent, _) => Ok(report),
        (Leftover::Unrecognised(why), _) => Err(error(format!(
            "{} is not something a migration left ({}). It was not touched; move it away yourself.",
            migrating.display(),
            why
        ))),
        (Leftover::Incomplete, true) => {
            // Make sure no migration is at work on it right now.
            let source = open_source(path, &mut report.warnings)?;
            std::fs::remove_dir_all(&migrating)?;
            swap::sync_dir(&parent)?;
            drop(source);
            report.status = MigrationStatus::CleanedUp;
            Ok(report)
        }
        (Leftover::Incomplete, false) => Err(error(format!(
            "{} is an incomplete copy and there is no database at {}. No migration leaves this state. {} Nothing was touched.",
            migrating.display(),
            path.display(),
            backups()
        ))),
        (Leftover::Complete(marker), false) => {
            // Interrupted between the two renames: the second is all that
            // is missing.
            swap::rename_durably(&migrating, path, &parent)?;
            report.status = MigrationStatus::Resumed;
            report.target_format = marker.format_version;
            report.backup = swap::backups_of(path).pop();
            Ok(report)
        }
        (Leftover::Complete(marker), true) => {
            // Interrupted before the first rename. The copy was verified
            // then; verify it again now, against the database as it is.
            let target = marker.format_version;
            report.target_format = target;
            let source = open_source(path, &mut report.warnings)?;
            report.source_format = Some(source.layout);
            let now = now_ms();
            let mut source_digest = DigestSink::new();
            let mut progress = Progress::new("reading the database", options.progress);
            export(&source.db, source.layout, now, tee!(&mut source_digest, &mut progress))?;
            let copy = DB::open_for_read_only(&source_options(), &migrating, false)?;
            let mut copy_digest = DigestSink::new();
            let mut progress = Progress::new("verifying the new copy", options.progress);
            export(&copy, target, now, tee!(&mut copy_digest, &mut progress))?;
            let sound = target != 2 || check::verify(&copy)?.is_clean();
            drop(copy);
            if source.layout == target || !sound || source_digest.digest() != copy_digest.digest() {
                return Err(error(format!(
                    "The copy at {} ({}; {}) is not a migration of the database at {} ({}; {}). Nothing was touched. \
                     If {} is the database you want, delete {}; if the copy is, move {} away and run this again.",
                    migrating.display(),
                    marker,
                    copy_digest.digest(),
                    path.display(),
                    source.marker.map(|m| m.to_string()).unwrap_or_else(|| "no marker".to_string()),
                    source_digest.digest(),
                    path.display(),
                    migrating.display(),
                    path.display()
                )));
            }
            report.digest = source_digest.digest();
            report.types = source_digest.types();
            let source_layout = source.layout;
            let Source { db, _lock: lock, .. } = source;
            drop(db);
            let backup = swap::backup_path(path, source_layout);
            swap::rename_durably(path, &backup, &parent)?;
            swap::rename_durably(&migrating, path, &parent)?;
            drop(lock);
            report.status = MigrationStatus::Resumed;
            report.backup = Some(backup);
            Ok(report)
        }
    }
}

/// Collects what a reader could not export.
#[derive(Default)]
struct ProblemCollector {
    problems: Vec<String>,
}

impl ExportSink for ProblemCollector {
    fn begin_key(&mut self, _info: &KeyInfo<'_>) -> Result<()> {
        Ok(())
    }

    fn element(&mut self, _element: &Element<'_>) -> Result<()> {
        Ok(())
    }

    fn end_key(&mut self) -> Result<()> {
        Ok(())
    }

    fn problem(&mut self, key: &[u8], problem: &Problem) -> Result<()> {
        self.problems.push(format!("key {}: {}", show_key(key), problem));
        Ok(())
    }
}

/// What is wrong with the write-ahead log of the database at `path`, which
/// [`open_source`] has just opened, if anything is.
///
/// The source is opened the way a server opens it by default: the log is
/// replayed up to the first record that is damaged or incomplete, and the
/// rest is dropped without a word. Here the log is replayed once more, in
/// the recovery mode that accepts a last record cut off at the end of a
/// file (what a crash leaves) and nothing else. If RocksDB refuses, the
/// log is damaged before its end, and what was read is the database
/// without every write recorded after the damage.
///
/// Not found this way: a log that was cut short, which looks like a crash,
/// and a log that a server has already replayed, which is gone.
fn wal_damage(path: &Path) -> Option<String> {
    let mut options = source_options();
    options.set_wal_recovery_mode(rocksdb::DBRecoveryMode::TolerateCorruptedTailRecords);
    match DB::open_for_read_only(&options, path, false) {
        Ok(_) => None,
        Err(e) => Some(format!(
            "the write-ahead log is damaged before its end ({}): a server started on this database replays the \
             log up to the damage and discards every write recorded after it, and so did this check",
            e
        )),
    }
}

/// Check the database at `path` without changing it: every value is
/// decoded, and a format-2 database is also put through the consistency
/// checker. The database must not be in use.
pub fn check_database(path: &Path) -> Result<CheckOutcome> {
    let mut warnings = Vec::new();
    let source = open_source(path, &mut warnings)?;
    for warning in warnings {
        log::warn!("{}", warning);
    }
    let mut problems = Vec::new();
    problems.extend(wal_damage(path));
    if source.layout == 2 {
        match check::verify(&source.db) {
            Ok(report) => problems.extend(report.problems),
            // A table file that cannot be read ends the checker. That is a
            // finding about the database, like the one the export below
            // makes when it runs into the same block.
            Err(e) => problems.push(format!("the consistency check stopped: {}", e)),
        }
    }
    let mut digest = DigestSink::new();
    let mut collector = ProblemCollector::default();
    let exported = export(&source.db, source.layout, now_ms(), tee!(&mut collector, &mut digest));
    problems.extend(collector.problems);
    if let Err(e) = exported {
        // Damage inside a per-element collection ends the export.
        problems.push(format!("reading stopped: {}", e));
    }
    Ok(CheckOutcome { marker: source.marker, format: source.layout, digest: digest.digest(), types: digest.types(), problems })
}

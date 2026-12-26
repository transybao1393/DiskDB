use crate::data_types::DataType;
use crate::error::{DiskDBError, Result};
use crate::storage::format::{self, FormatMarker, CURRENT_FORMAT_VERSION, FORMAT_MARKER_KEY};
use crate::storage::Storage;
use async_trait::async_trait;
use crate::config::{Config, SyncMode};
use rocksdb::checkpoint::Checkpoint;
use rocksdb::{BlockBasedOptions, Cache, DBCompressionType, IteratorMode, Options, WriteBatch, WriteOptions, DB};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
}

impl Default for StorageOptions {
    fn default() -> Self {
        Self {
            block_cache_bytes: 64 * 1024 * 1024,
            background_threads: num_cpus::get(),
            backup_dir: None,
            sync_mode: SyncMode::default(),
            sync_interval: Duration::from_secs(1),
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
            ..Self::default()
        }
    }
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
                            Some(db) => match db.flush_wal(true) {
                                Ok(()) => {
                                    state.syncs.fetch_add(1, Ordering::SeqCst);
                                }
                                Err(e) => {
                                    // Leave it marked so the next tick retries.
                                    state.dirty.store(true, Ordering::SeqCst);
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

pub struct RocksDBStorage {
    // Declared before `db` so the flusher is stopped and joined while the
    // database is still open.
    _flusher: Option<WalFlusher>,
    db: Arc<DB>,
    backup_dir: PathBuf,
    sync_mode: SyncMode,
    sync_state: Arc<SyncState>,
    format: FormatMarker,
}

impl RocksDBStorage {
    /// Open (or create) a database with the default options.
    pub fn new<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::with_options(path, &StorageOptions::default())
    }

    /// Open (or create) a database with explicit tuning and backup settings.
    pub fn with_options<P: AsRef<Path>>(path: P, options: &StorageOptions) -> Result<Self> {
        let path = path.as_ref();

        let mut opts = Options::default();
        opts.create_if_missing(true);
        // LZ4 is cheap enough to leave on for every level. Files written with
        // another codec by an earlier version stay readable.
        opts.set_compression_type(DBCompressionType::Lz4);
        opts.increase_parallelism(options.background_threads.clamp(1, 64) as i32);

        let mut table = BlockBasedOptions::default();
        // Most commands are point lookups; a bloom filter lets a lookup for a
        // missing key skip reading data blocks.
        table.set_bloom_filter(10.0, false);
        table.set_block_cache(&Cache::new_lru_cache(options.block_cache_bytes));
        opts.set_block_based_table_factory(&table);

        let db = DB::open(&opts, path)?;
        // Before anything else touches the data: refuse a format this binary
        // cannot handle, and stamp a new or unmarked database.
        let format = check_or_stamp_format(&db)?;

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

        Ok(Self {
            _flusher: flusher,
            db,
            backup_dir,
            sync_mode: options.sync_mode,
            sync_state,
            format,
        })
    }

    /// The storage format marker of the open database, as found (or written)
    /// when it was opened.
    pub fn format(&self) -> FormatMarker {
        self.format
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
    ///
    /// With [`SyncMode::Always`] the write waits for a disk sync, so it runs
    /// on the blocking pool instead of an async worker thread. Unsynced
    /// writes only append to the WAL buffer and the memtable and stay inline.
    async fn write(&self, batch: WriteBatch) -> Result<()> {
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
                self.db.write(batch)?;
                self.sync_state.dirty.store(true, Ordering::SeqCst);
            }
            SyncMode::No => {
                self.db.write(batch)?;
            }
        }
        Ok(())
    }

    /// Directory that [`Storage::backup`] writes to.
    pub fn backup_dir(&self) -> &Path {
        &self.backup_dir
    }
}

/// Apply the open-time format rules and return the database's marker.
///
/// This reads and writes the marker with the raw database handle, below the
/// reserved-key guard that client commands go through.
fn check_or_stamp_format(db: &DB) -> Result<FormatMarker> {
    if let Some(bytes) = db.get(FORMAT_MARKER_KEY)? {
        let marker = FormatMarker::decode(&bytes)?;
        marker.check_supported()?;
        if marker.format_version > CURRENT_FORMAT_VERSION {
            log::warn!(
                "Database is at {}; this binary writes format version {} and leaves the marker as it is",
                marker,
                CURRENT_FORMAT_VERSION
            );
        }
        // Never rewritten here, in particular never downward.
        return Ok(marker);
    }

    // No marker. The marker is the only reserved record, so any entry at all
    // means data from before the marker existed (format version 0).
    let mut entries = db.iterator(IteratorMode::Start);
    let has_data = match entries.next() {
        Some(entry) => {
            entry?;
            true
        }
        None => false,
    };
    drop(entries);

    let marker = FormatMarker::CURRENT;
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
fn validate_backup_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if valid {
        Ok(())
    } else {
        Err(DiskDBError::Command(
            "Invalid backup name: use 1-64 letters, digits, '-', '_' or '.', not starting with '.'".to_string(),
        ))
    }
}

#[async_trait]
impl Storage for RocksDBStorage {
    async fn get(&self, key: &str) -> Result<Option<DataType>> {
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
        check_user_key(key)?;
        let serialized = bincode::serialize(&value)
            .map_err(|e| DiskDBError::Database(format!("Serialization error: {}", e)))?;
        let mut batch = WriteBatch::default();
        batch.put(key.as_bytes(), serialized);
        self.write(batch).await
    }

    async fn delete(&self, key: &str) -> Result<bool> {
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
        check_user_key(key)?;
        Ok(self.db.get(key.as_bytes())?.is_some())
    }

    async fn get_type(&self, key: &str) -> Result<Option<String>> {
        check_user_key(key)?;
        match self.get(key).await? {
            Some(data) => Ok(Some(data.type_name().to_string())),
            None => Ok(None),
        }
    }
    
    async fn delete_multiple(&self, keys: &[String]) -> Result<usize> {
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
        let name = match name {
            Some(name) => name.to_string(),
            None => {
                let millis = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                format!("backup-{}", millis)
            }
        };
        validate_backup_name(&name)?;

        let target = self.backup_dir.join(&name);
        let backup_dir = self.backup_dir.clone();
        let db = self.db.clone();

        // A checkpoint flushes and links or copies files, so keep it off the
        // async worker threads.
        let result = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            std::fs::create_dir_all(&backup_dir)?;
            if target.exists() {
                return Err(DiskDBError::Command(format!("Backup '{}' already exists", name)));
            }
            Checkpoint::new(&db)?.create_checkpoint(&target)?;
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
            let synced = db.flush_wal(true).and_then(|()| db.flush());
            if synced.is_err() {
                state.dirty.store(true, Ordering::SeqCst);
            }
            Ok(synced?)
        })
        .await
        .map_err(|e| DiskDBError::Database(format!("Flush task failed: {}", e)))?
    }

    async fn exists_multiple(&self, keys: &[String]) -> Result<usize> {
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
use crate::data_types::DataType;
use crate::error::{DiskDBError, Result};
use crate::storage::Storage;
use async_trait::async_trait;
use crate::config::Config;
use rocksdb::checkpoint::Checkpoint;
use rocksdb::{BlockBasedOptions, Cache, DBCompressionType, Options, WriteBatch, DB};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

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
}

impl Default for StorageOptions {
    fn default() -> Self {
        Self {
            block_cache_bytes: 64 * 1024 * 1024,
            background_threads: num_cpus::get(),
            backup_dir: None,
        }
    }
}

impl From<&Config> for StorageOptions {
    fn from(config: &Config) -> Self {
        Self {
            block_cache_bytes: config.block_cache_mb * 1024 * 1024,
            background_threads: config.thread_pool_size,
            backup_dir: config.backup_path.clone(),
        }
    }
}

pub struct RocksDBStorage {
    db: Arc<DB>,
    backup_dir: PathBuf,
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

        let backup_dir = options
            .backup_dir
            .clone()
            .unwrap_or_else(|| default_backup_dir(path));

        Ok(Self {
            db: Arc::new(db),
            backup_dir,
        })
    }

    /// Directory that [`Storage::backup`] writes to.
    pub fn backup_dir(&self) -> &Path {
        &self.backup_dir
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
        let serialized = bincode::serialize(&value)
            .map_err(|e| DiskDBError::Database(format!("Serialization error: {}", e)))?;
        self.db.put(key.as_bytes(), serialized)?;
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<bool> {
        let exists = self.exists(key).await?;
        if exists {
            self.db.delete(key.as_bytes())?;
        }
        Ok(exists)
    }

    async fn exists(&self, key: &str) -> Result<bool> {
        Ok(self.db.get(key.as_bytes())?.is_some())
    }

    async fn get_type(&self, key: &str) -> Result<Option<String>> {
        match self.get(key).await? {
            Some(data) => Ok(Some(data.type_name().to_string())),
            None => Ok(None),
        }
    }
    
    async fn delete_multiple(&self, keys: &[String]) -> Result<usize> {
        let mut batch = WriteBatch::default();
        let mut deleted = 0;
        
        for key in keys {
            if self.exists(key).await? {
                batch.delete(key.as_bytes());
                deleted += 1;
            }
        }
        
        if deleted > 0 {
            self.db.write(batch)?;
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

    async fn exists_multiple(&self, keys: &[String]) -> Result<usize> {
        let mut count = 0;
        for key in keys {
            if self.exists(key).await? {
                count += 1;
            }
        }
        Ok(count)
    }
}
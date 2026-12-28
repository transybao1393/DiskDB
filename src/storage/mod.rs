use crate::data_types::{DataType, WRONGTYPE};
use crate::error::{DiskDBError, Result};
use async_trait::async_trait;

pub mod engine;
pub mod format;
pub mod keywalk;
pub mod migrate;
pub mod rocksdb_storage;
pub mod v2;

use engine::CommandEngine;

/// What a storage engine reports about itself for `INFO` and the metrics
/// endpoint. Numbers and names only: never a key or a value.
#[derive(Debug, Clone)]
pub struct StorageStats {
    /// The engine's name, `rocksdb` for [`rocksdb_storage::RocksDBStorage`].
    pub engine: &'static str,
    /// The storage format of the open database, if the engine has formats.
    pub storage_format: Option<u32>,
    /// `always`, `everysec` or `no`, as `DISKDB_SYNC` spells them.
    pub sync_mode: Option<&'static str>,
    /// The background sync of the write-ahead log. `None` unless the sync
    /// mode is `everysec`, the only mode that has one.
    pub wal_sync: Option<WalSyncStats>,
    /// Backups taken since the database was opened, if the engine can take
    /// any.
    pub backup: Option<BackupStats>,
    /// Sizes and states of the engine, each printed as one line of the
    /// `storage` section of `INFO` and as one gauge of the metrics endpoint.
    pub gauges: Vec<StorageGauge>,
}

impl Default for StorageStats {
    fn default() -> Self {
        Self { engine: "unknown", storage_format: None, sync_mode: None, wal_sync: None, backup: None, gauges: Vec::new() }
    }
}

/// See [`StorageStats::wal_sync`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WalSyncStats {
    /// When the write-ahead log was last synced, in milliseconds since
    /// 1970; 0 if it has not been since the database was opened. The log
    /// is only synced when something was written since the last sync, so
    /// an old time on an idle database means nothing; an old time together
    /// with `unsynced_writes` means syncs are not getting through.
    pub last_sync_unix_ms: u64,
    /// True if something was written since the last sync began.
    pub unsynced_writes: bool,
    pub syncs: u64,
    pub failures: u64,
}

/// See [`StorageStats::backup`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackupStats {
    /// When the last successful backup finished, in seconds since 1970; 0
    /// if there was none since the database was opened.
    pub last_success_unix: u64,
    /// How the last backup ended; `None` if none was taken. A request that
    /// was refused before anything was written (a name that is in use or
    /// not allowed) is not a backup.
    pub last_ok: Option<bool>,
    pub completed: u64,
    pub failed: u64,
    pub in_progress: bool,
}

/// One number a storage engine reports. See [`StorageStats::gauges`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageGauge {
    /// Lower case with underscores, for example `rocksdb_memtable_bytes`.
    pub name: &'static str,
    /// One line saying what the number is.
    pub help: &'static str,
    pub value: u64,
}

#[async_trait]
pub trait Storage: Send + Sync {
    // Basic operations
    async fn get(&self, key: &str) -> Result<Option<DataType>>;
    async fn set(&self, key: &str, value: DataType) -> Result<()>;
    async fn delete(&self, key: &str) -> Result<bool>;
    async fn exists(&self, key: &str) -> Result<bool>;
    async fn get_type(&self, key: &str) -> Result<Option<String>>;
    
    // Batch operations
    async fn delete_multiple(&self, keys: &[String]) -> Result<usize>;
    async fn exists_multiple(&self, keys: &[String]) -> Result<usize>;

    /// Write a consistent snapshot of the whole database and return where it
    /// was written. `name` selects the snapshot's name; `None` picks one.
    async fn backup(&self, _name: Option<&str>) -> Result<String> {
        Err(DiskDBError::Command("BACKUP is not supported by this storage engine".to_string()))
    }
    
    /// Force everything written so far to stable storage. Engines with
    /// nothing to flush can keep this default, which does nothing.
    async fn flush(&self) -> Result<()> {
        Ok(())
    }

    /// What the engine reports about itself. Must be cheap: `INFO` and
    /// every scrape of the metrics endpoint call it.
    fn stats(&self) -> StorageStats {
        StorageStats::default()
    }

    /// The exact number of keys that hold a value at `now_ms` (milliseconds
    /// since 1970), for `DBSIZE`.
    async fn key_count(&self, _now_ms: u64) -> Result<u64> {
        Err(DiskDBError::Command("DBSIZE is not supported by this storage engine".to_string()))
    }

    /// One step of a walk over the keys in ascending order, for `SCAN` and
    /// `KEYS`. See [`crate::keyscan`].
    async fn key_page(&self, _walk: crate::keyscan::KeyWalk) -> Result<crate::keyscan::KeyPage> {
        Err(DiskDBError::Command("ERR SCAN and KEYS are not supported by this storage engine".to_string()))
    }

    /// Store a string at each key, replacing whatever is there, for `MSET`.
    /// An engine that can must apply all of them in one atomic write; this
    /// default sets them one after the other.
    async fn set_strings(&self, pairs: Vec<(String, String)>) -> Result<()> {
        for (key, value) in pairs {
            self.set(&key, DataType::String(value)).await?;
        }
        Ok(())
    }

    /// The engine that runs commands for this storage's on-disk format, if
    /// the format has one of its own. With the default `None`,
    /// [`CommandExecutor`](crate::commands::CommandExecutor) runs commands
    /// with its built-in code on top of `get` and `set`.
    fn command_engine(&self) -> Option<&dyn CommandEngine> {
        None
    }

    // Type-safe get operations
    async fn get_string(&self, key: &str) -> Result<Option<String>> {
        match self.get(key).await? {
            Some(DataType::String(s)) => Ok(Some(s)),
            Some(_) => Err(DiskDBError::Command(WRONGTYPE.to_string())),
            None => Ok(None),
        }
    }
    
    async fn get_or_create_list(&self, key: &str) -> Result<DataType> {
        match self.get(key).await? {
            Some(data) => match data {
                DataType::List(_) => Ok(data),
                _ => Err(DiskDBError::Command(WRONGTYPE.to_string())),
            },
            None => Ok(DataType::List(Vec::new())),
        }
    }
    
    async fn get_or_create_set(&self, key: &str) -> Result<DataType> {
        match self.get(key).await? {
            Some(data) => match data {
                DataType::Set(_) => Ok(data),
                _ => Err(DiskDBError::Command(WRONGTYPE.to_string())),
            },
            None => Ok(DataType::Set(std::collections::HashSet::new())),
        }
    }
    
    async fn get_or_create_hash(&self, key: &str) -> Result<DataType> {
        match self.get(key).await? {
            Some(data) => match data {
                DataType::Hash(_) => Ok(data),
                _ => Err(DiskDBError::Command(WRONGTYPE.to_string())),
            },
            None => Ok(DataType::Hash(std::collections::HashMap::new())),
        }
    }
    
    async fn get_or_create_sorted_set(&self, key: &str) -> Result<DataType> {
        match self.get(key).await? {
            Some(data) => match data {
                DataType::SortedSet(_) => Ok(data),
                _ => Err(DiskDBError::Command(WRONGTYPE.to_string())),
            },
            None => Ok(DataType::SortedSet(std::collections::BTreeMap::new())),
        }
    }
    
    async fn get_or_create_stream(&self, key: &str) -> Result<DataType> {
        match self.get(key).await? {
            Some(data) => match data {
                DataType::Stream(_) => Ok(data),
                _ => Err(DiskDBError::Command(WRONGTYPE.to_string())),
            },
            None => Ok(DataType::Stream(Vec::new())),
        }
    }
}
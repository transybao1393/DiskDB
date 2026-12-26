use crate::data_types::{DataType, WRONGTYPE};
use crate::error::{DiskDBError, Result};
use async_trait::async_trait;

pub mod engine;
pub mod format;
pub mod migrate;
pub mod rocksdb_storage;
pub mod v2;

use engine::CommandEngine;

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
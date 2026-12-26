use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::{Config, Result, Server};
use log::info;
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();
    info!("Starting DiskDB...");

    let config = Config::from_env();
    let storage = Arc::new(RocksDBStorage::with_options(
        &config.database_path,
        &StorageOptions::from(&config),
    )?);
    let server = Server::new(config, storage)?;

    server.start().await
}

use diskdb::network::buffer_pool::BufferPool;
use diskdb::storage::rocksdb_storage::RocksDBStorage;
use diskdb::{Config, OptimizedServer};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;

async fn start_optimized_server(port: u16) -> TempDir {
    let dir = TempDir::new().unwrap();
    let mut config = Config::new();
    config.server_port = port;

    let storage = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
    let server = OptimizedServer::new(config, storage).unwrap();
    tokio::spawn(async move {
        let _ = server.start().await;
    });

    tokio::time::sleep(Duration::from_millis(200)).await;
    dir
}

/// A client that sends one command and waits must get its reply right away,
/// not after the pipeline fills up or the idle timeout fires.
#[tokio::test]
async fn optimized_server_answers_single_requests_immediately() {
    let _dir = start_optimized_server(16420).await;

    let stream = TcpStream::connect("127.0.0.1:16420").await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);

    for (cmd, expected) in [("SET k v", "OK"), ("GET k", "v"), ("INCR n", "1")] {
        writer.write_all(format!("{}\n", cmd).as_bytes()).await.unwrap();
        let mut line = String::new();
        timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .expect("reply should arrive without waiting for more requests")
            .unwrap();
        assert_eq!(line.trim(), expected, "reply to {}", cmd);
    }
}

/// Commands sent in one write are answered in order.
#[tokio::test]
async fn optimized_server_answers_pipelined_requests_in_order() {
    let _dir = start_optimized_server(16421).await;

    let stream = TcpStream::connect("127.0.0.1:16421").await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);

    let mut batch = String::new();
    for i in 0..250 {
        batch.push_str(&format!("SET key{} value{}\nGET key{}\n", i, i, i));
    }
    writer.write_all(batch.as_bytes()).await.unwrap();

    for i in 0..250 {
        for expected in ["OK".to_string(), format!("value{}", i)] {
            let mut line = String::new();
            timeout(Duration::from_secs(5), reader.read_line(&mut line))
                .await
                .expect("pipelined reply should arrive")
                .unwrap();
            assert_eq!(line.trim(), expected);
        }
    }
}

#[tokio::test]
async fn buffer_pool_reuses_returned_buffers() {
    let pool = BufferPool::new();
    assert_eq!(pool.stats().medium_buffers, 0);

    {
        let mut buffer = pool.get(4096).await;
        buffer.as_mut().extend_from_slice(b"test data");
        assert_eq!(buffer.len(), 9);
    }
    assert_eq!(pool.stats().medium_buffers, 1, "dropped buffer returns to the pool");

    let buffer = pool.get(4096).await;
    assert!(buffer.is_empty(), "reused buffer is cleared");
    assert_eq!(pool.stats().medium_buffers, 0);

    // A frozen buffer is handed to the caller and must not come back.
    let frozen = buffer.freeze();
    assert!(frozen.is_empty());
    assert_eq!(pool.stats().medium_buffers, 0);
}

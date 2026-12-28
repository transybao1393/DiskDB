use criterion::{criterion_group, criterion_main, Criterion, BenchmarkId, BatchSize};
use diskdb::{OptimizedServer, Server, Config, OptimizedClient};
use diskdb::storage::rocksdb_storage::RocksDBStorage;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::runtime::Runtime;

/// Start a server on a free port of the loopback interface and return the
/// port, so the benchmark never collides with a Redis on 6379 or a DiskDB
/// on 6380.
fn setup_server(optimized: bool) -> (TempDir, Runtime, u16) {
    let temp_dir = TempDir::new().unwrap();
    let storage = Arc::new(RocksDBStorage::new(temp_dir.path().to_str().unwrap()).unwrap());

    let mut config = Config::default();
    config.server_port = 0;
    config.use_tls = false;

    let rt = Runtime::new().unwrap();

    // Bound before this returns: a client can connect at once.
    let port = rt.block_on(async move {
        if optimized {
            let bound = OptimizedServer::new(config, storage).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _ = bound.serve().await;
            });
            port
        } else {
            let bound = Server::new(config, storage).unwrap().bind().await.unwrap();
            let port = bound.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _ = bound.serve().await;
            });
            port
        }
    });

    (temp_dir, rt, port)
}

fn benchmark_single_request(c: &mut Criterion) {
    let mut group = c.benchmark_group("single_request");
    group.measurement_time(Duration::from_secs(10));
    
    // Standard server
    let (_temp1, rt1, port) = setup_server(false);
    let addr1 = format!("127.0.0.1:{}", port);
    group.bench_function("standard", |b| {
        b.iter_batched(
            || {
                rt1.block_on(async {
                    tokio::net::TcpStream::connect(&addr1).await.unwrap()
                })
            },
            |mut stream| {
                rt1.block_on(async {
                    use tokio::io::{AsyncWriteExt, AsyncBufReadExt, BufReader};
                    
                    stream.write_all(b"SET key1 value1\n").await.unwrap();
                    
                    let mut reader = BufReader::new(&mut stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    
                    assert!(line.contains("OK"));
                })
            },
            BatchSize::SmallInput,
        );
    });
    
    // Optimized server
    let (_temp2, rt2, port) = setup_server(true);
    let addr2 = format!("127.0.0.1:{}", port);
    group.bench_function("optimized", |b| {
        b.iter_batched(
            || {
                rt2.block_on(async {
                    tokio::net::TcpStream::connect(&addr2).await.unwrap()
                })
            },
            |mut stream| {
                rt2.block_on(async {
                    use tokio::io::{AsyncWriteExt, AsyncBufReadExt, BufReader};
                    
                    stream.write_all(b"SET key1 value1\n").await.unwrap();
                    
                    let mut reader = BufReader::new(&mut stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    
                    assert!(line.contains("OK"));
                })
            },
            BatchSize::SmallInput,
        );
    });
    
    group.finish();
}

fn benchmark_pipeline_requests(c: &mut Criterion) {
    let mut group = c.benchmark_group("pipeline_requests");
    group.measurement_time(Duration::from_secs(10));
    
    let batch_sizes = vec![10, 50, 100];
    
    for batch_size in batch_sizes {
        // Standard server (no pipelining)
        let (_temp1, rt1, port) = setup_server(false);
        let addr1 = format!("127.0.0.1:{}", port);
        group.bench_with_input(
            BenchmarkId::new("standard", batch_size),
            &batch_size,
            |b, &size| {
                b.iter_batched(
                    || {
                        rt1.block_on(async {
                            tokio::net::TcpStream::connect(&addr1).await.unwrap()
                        })
                    },
                    |mut stream| {
                        rt1.block_on(async {
                            use tokio::io::{AsyncWriteExt, AsyncBufReadExt, BufReader};
                            
                            // Send multiple requests
                            for i in 0..size {
                                let cmd = format!("SET key{} value{}\n", i, i);
                                stream.write_all(cmd.as_bytes()).await.unwrap();
                            }
                            
                            // Read responses
                            let mut reader = BufReader::new(&mut stream);
                            for _ in 0..size {
                                let mut line = String::new();
                                reader.read_line(&mut line).await.unwrap();
                            }
                        })
                    },
                    BatchSize::SmallInput,
                );
            }
        );
        
        // Optimized server with pipelining
        let (_temp2, rt2, port) = setup_server(true);
        let addr2 = format!("127.0.0.1:{}", port);
        group.bench_with_input(
            BenchmarkId::new("optimized", batch_size),
            &batch_size,
            |b, &size| {
                b.iter_batched(
                    || {
                        rt2.block_on(async {
                            tokio::net::TcpStream::connect(&addr2).await.unwrap()
                        })
                    },
                    |mut stream| {
                        rt2.block_on(async {
                            use tokio::io::{AsyncWriteExt, AsyncBufReadExt, BufReader};
                            
                            // Send all requests at once (pipelined)
                            let mut batch = Vec::new();
                            for i in 0..size {
                                batch.extend_from_slice(format!("SET key{} value{}\n", i, i).as_bytes());
                            }
                            stream.write_all(&batch).await.unwrap();
                            
                            // Read all responses
                            let mut reader = BufReader::new(&mut stream);
                            for _ in 0..size {
                                let mut line = String::new();
                                reader.read_line(&mut line).await.unwrap();
                            }
                        })
                    },
                    BatchSize::SmallInput,
                );
            }
        );
    }
    
    group.finish();
}

fn benchmark_client_connection_pool(c: &mut Criterion) {
    let mut group = c.benchmark_group("connection_pool");
    
    let (_temp, rt, port) = setup_server(true);
    let addr = format!("127.0.0.1:{}", port);
    
    // Without connection pool
    group.bench_function("no_pool", |b| {
        b.iter(|| {
            rt.block_on(async {
                let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
                use tokio::io::{AsyncWriteExt, AsyncBufReadExt, BufReader};
                
                stream.write_all(b"PING\n").await.unwrap();
                
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
            })
        });
    });
    
    // With connection pool
    let client = rt.block_on(async {
        OptimizedClient::connect(&addr).await.unwrap()
    });
    
    group.bench_function("with_pool", |b| {
        b.iter(|| {
            rt.block_on(async {
                client.ping().await.unwrap();
            })
        });
    });
    
    group.finish();
}

fn benchmark_large_response(c: &mut Criterion) {
    let mut group = c.benchmark_group("large_response");
    group.measurement_time(Duration::from_secs(10));
    
    // Prepare large data
    let large_value = "x".repeat(1024 * 100); // 100KB
    
    // Standard server
    let (_temp1, rt1, port) = setup_server(false);
    let addr1 = format!("127.0.0.1:{}", port);
    rt1.block_on(async {
        let mut stream = tokio::net::TcpStream::connect(&addr1).await.unwrap();
        use tokio::io::{AsyncWriteExt, AsyncBufReadExt, BufReader};
        
        let cmd = format!("SET largekey {}\n", large_value);
        stream.write_all(cmd.as_bytes()).await.unwrap();
        
        let mut reader = BufReader::new(&mut stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
    });
    
    group.bench_function("standard", |b| {
        b.iter_batched(
            || {
                rt1.block_on(async {
                    tokio::net::TcpStream::connect(&addr1).await.unwrap()
                })
            },
            |mut stream| {
                rt1.block_on(async {
                    use tokio::io::{AsyncWriteExt, AsyncBufReadExt, BufReader};
                    
                    stream.write_all(b"GET largekey\n").await.unwrap();
                    
                    let mut reader = BufReader::new(&mut stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                })
            },
            BatchSize::SmallInput,
        );
    });
    
    // Optimized server with buffer pool
    let (_temp2, rt2, port) = setup_server(true);
    let addr2 = format!("127.0.0.1:{}", port);
    rt2.block_on(async {
        let mut stream = tokio::net::TcpStream::connect(&addr2).await.unwrap();
        use tokio::io::{AsyncWriteExt, AsyncBufReadExt, BufReader};
        
        let cmd = format!("SET largekey {}\n", large_value);
        stream.write_all(cmd.as_bytes()).await.unwrap();
        
        let mut reader = BufReader::new(&mut stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
    });
    
    group.bench_function("optimized", |b| {
        b.iter_batched(
            || {
                rt2.block_on(async {
                    tokio::net::TcpStream::connect(&addr2).await.unwrap()
                })
            },
            |mut stream| {
                rt2.block_on(async {
                    use tokio::io::{AsyncWriteExt, AsyncBufReadExt, BufReader};
                    
                    stream.write_all(b"GET largekey\n").await.unwrap();
                    
                    let mut reader = BufReader::new(&mut stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                })
            },
            BatchSize::SmallInput,
        );
    });
    
    group.finish();
}

criterion_group!(
    benches,
    benchmark_single_request,
    benchmark_pipeline_requests,
    benchmark_client_connection_pool,
    benchmark_large_response
);
criterion_main!(benches);
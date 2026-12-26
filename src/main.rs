use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::{BoundServer, Config, Result, Server};
use log::info;
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();
    info!("Starting DiskDB...");

    let config = match Config::from_env() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("diskdb: {}", e);
            std::process::exit(2);
        }
    };
    info!("Sync mode: {}", config.sync_mode);
    let storage = match RocksDBStorage::with_options(&config.database_path, &StorageOptions::from(&config)) {
        Ok(storage) => Arc::new(storage),
        Err(e) => {
            eprintln!("diskdb: cannot open database at {}: {}", config.database_path.display(), e);
            std::process::exit(1);
        }
    };
    info!("Storage: {}", storage.format());
    let server = Server::new(config, storage)?;

    // Installed before the server listens, so a signal is never missed.
    let shutdown = shutdown_on_signal()?;
    let bound = match server.bind().await {
        Ok(bound) => bound,
        Err(e) => {
            eprintln!("diskdb: cannot listen: {}", e);
            std::process::exit(1);
        }
    };
    announce_listeners(&bound);
    bound.serve_with_shutdown(shutdown).await
}

/// Print one `listening ...` line per listener to stdout, so a supervisor
/// or test can read the address in use (the real port when `DISKDB_PORT=0`).
///
/// A stdout that cannot be written to (closed by the parent) does not stop
/// the server.
fn announce_listeners(bound: &BoundServer) {
    use std::io::Write;

    let mut lines = String::new();
    if let Some(addr) = bound.local_addr() {
        lines.push_str(&format!("listening tcp {}\n", addr));
    }
    if let Some(path) = bound.unix_socket_path() {
        lines.push_str(&format!("listening unix {}\n", path.display()));
    }
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(lines.as_bytes()).and_then(|()| stdout.flush());
}

/// Install the signal handlers and return a future that completes on the
/// first SIGTERM or SIGINT. A second signal while the server is shutting
/// down exits the process immediately with status 1.
#[cfg(unix)]
fn shutdown_on_signal() -> std::io::Result<impl std::future::Future<Output = ()> + Send> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let (started, shutdown) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        let name = tokio::select! {
            _ = sigterm.recv() => "SIGTERM",
            _ = sigint.recv() => "SIGINT",
        };
        info!("Received {}, shutting down", name);
        let _ = started.send(());

        let name = tokio::select! {
            _ = sigterm.recv() => "SIGTERM",
            _ = sigint.recv() => "SIGINT",
        };
        eprintln!("diskdb: received {} during shutdown, exiting immediately", name);
        std::process::exit(1);
    });

    Ok(async move {
        let _ = shutdown.await;
    })
}

#[cfg(not(unix))]
fn shutdown_on_signal() -> std::io::Result<impl std::future::Future<Output = ()> + Send> {
    let (started, shutdown) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_err() {
            // No handler could be installed: keep serving.
            std::future::pending::<()>().await;
        }
        info!("Received Ctrl-C, shutting down");
        let _ = started.send(());

        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("diskdb: received Ctrl-C during shutdown, exiting immediately");
            std::process::exit(1);
        }
    });

    Ok(async move {
        let _ = shutdown.await;
    })
}

use diskdb::storage::migrate::{self, MigrateOptions, MigrationStatus};
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::{BoundServer, Config, Result, Server};
use log::info;
use std::path::PathBuf;
use std::sync::Arc;

const USAGE: &str = "\
Usage:
  diskdb
      Run the server. It is configured with DISKDB_* environment variables.
      A database that does not exist yet is created in storage format 2
      (DISKDB_STORAGE_FORMAT=1 creates it in format 1). An existing
      database is served in the format it was created in.

  diskdb migrate --to <1|2> [--path <dir>] [--check-only]
                 [--max-v1-value-bytes <n>] [--no-space-check] [--quiet]
      Convert the database to another storage format. The database is read,
      a new copy is built beside it and verified, and the two are swapped;
      the old one is kept as <dir>.pre-migration-v<n>-<time>. The server
      must not be running. With --check-only nothing is written: the
      database is read and the keys that cannot be migrated are listed.

  diskdb migrate --resume [--path <dir>]
      Finish, or clean up after, a migration that was interrupted.

  diskdb check [--path <dir>]
      Read the whole database and check it, without changing it.

  --path defaults to DISKDB_PATH, and then to the server's default.

Exit status: 0 on success; 1 on an error; 2 for a bad command line;
3 when the database cannot be migrated as it is (the keys in the way are
listed on standard output, one per line: key, tab, reason) or when
`check` finds a problem (listed the same way).
";

fn main() -> Result<()> {
    env_logger::init();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments.first().map(String::as_str) {
        // No arguments: the server, as always.
        None => serve(),
        Some("migrate") => std::process::exit(migrate_command(&arguments[1..])),
        Some("check") => std::process::exit(check_command(&arguments[1..])),
        Some("help" | "--help" | "-h") => {
            print!("{}", USAGE);
            Ok(())
        }
        Some(other) => {
            eprintln!("diskdb: unknown argument '{}'\n\n{}", other, USAGE);
            std::process::exit(2);
        }
    }
}

/// A bad command line: say why, show the usage, and return the exit status.
fn usage_error(message: &str) -> i32 {
    eprintln!("diskdb: {}\n\n{}", message, USAGE);
    2
}

/// The database a subcommand works on: `--path`, else `DISKDB_PATH`, else
/// the server's default.
fn database_path(explicit: Option<PathBuf>) -> PathBuf {
    explicit
        .or_else(|| std::env::var_os("DISKDB_PATH").filter(|path| !path.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| Config::default().database_path)
}

/// `diskdb migrate ...`. Returns the exit status.
fn migrate_command(arguments: &[String]) -> i32 {
    let mut options = MigrateOptions::to(0);
    options.progress = true;
    let mut target = None;
    let mut path = None;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--to" => match arguments.next().map(|value| value.parse::<u32>()) {
                Some(Ok(version @ (1 | 2))) => target = Some(version),
                _ => return usage_error("--to needs a storage format: 1 or 2"),
            },
            "--path" => match arguments.next() {
                Some(value) if !value.is_empty() => path = Some(PathBuf::from(value)),
                _ => return usage_error("--path needs a directory"),
            },
            "--max-v1-value-bytes" => match arguments.next().map(|value| value.parse::<u64>()) {
                Some(Ok(bytes)) => options.max_v1_value_bytes = bytes,
                _ => return usage_error("--max-v1-value-bytes needs a number of bytes"),
            },
            // `--check` is the name the design document used.
            "--check-only" | "--check" => options.check_only = true,
            "--resume" => options.resume = true,
            "--no-space-check" => options.skip_space_check = true,
            "--quiet" => options.progress = false,
            other => return usage_error(&format!("unknown argument '{}' for migrate", other)),
        }
    }
    match (options.resume, target) {
        (true, _) if options.check_only => return usage_error("--resume and --check-only cannot be used together"),
        (true, _) => {}
        (false, Some(target)) => options.target_format = target,
        (false, None) => return usage_error("migrate needs --to <1|2> (or --resume)"),
    }
    let path = database_path(path);

    let report = match migrate::migrate(&path, &options) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("diskdb: migration failed: {}", e);
            return 1;
        }
    };
    {
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        for refusal in &report.refusals {
            let _ = writeln!(stdout, "{}", refusal);
        }
        for problem in &report.source_problems {
            let _ = writeln!(stdout, "{}", problem);
        }
        let _ = stdout.flush();
    }
    eprint!("{}", report);
    match report.status {
        MigrationStatus::Refused | MigrationStatus::SourceDamaged => 3,
        _ => 0,
    }
}

/// `diskdb check ...`. Returns the exit status.
fn check_command(arguments: &[String]) -> i32 {
    let mut path = None;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--path" => match arguments.next() {
                Some(value) if !value.is_empty() => path = Some(PathBuf::from(value)),
                _ => return usage_error("--path needs a directory"),
            },
            other => return usage_error(&format!("unknown argument '{}' for check", other)),
        }
    }
    let path = database_path(path);
    let outcome = match migrate::check_database(&path) {
        Ok(outcome) => outcome,
        // RocksDB could not open the files because of what is in them: a
        // table file whose index or footer is damaged, a damaged manifest.
        // That is a finding about the database, not a failure to check it.
        Err(e) if e.to_string().contains("Corruption: ") => {
            println!("the database cannot be opened: {}", e);
            eprintln!("diskdb: {}: 1 problem(s) found; the database is damaged and could not be read", path.display());
            return 3;
        }
        Err(e) => {
            eprintln!("diskdb: check failed: {}", e);
            return 1;
        }
    };
    for problem in &outcome.problems {
        println!("{}", problem);
    }
    let marker = outcome.marker.map(|marker| marker.to_string()).unwrap_or_else(|| "no format marker".to_string());
    eprintln!(
        "{}: storage format {} ({}). Keys: {} ({}). Elements: {}. Content digest: {:016x}{:016x}.",
        path.display(),
        outcome.format,
        marker,
        outcome.digest.keys,
        outcome.types,
        outcome.digest.elements,
        outcome.digest.sum,
        outcome.digest.xor
    );
    if outcome.is_clean() {
        eprintln!("No problems found.");
        0
    } else {
        eprintln!("{} problem(s) found (listed on standard output).", outcome.problems.len());
        3
    }
}

#[tokio::main]
async fn serve() -> Result<()> {
    info!("Starting DiskDB...");

    let config = match Config::from_env() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("diskdb: {}", e);
            std::process::exit(2);
        }
    };
    info!("Sync mode: {}", config.sync_mode);
    info!("Write-ahead log recovery: {}", config.wal_recovery);
    // Before the database is opened, and so before an empty one could be
    // created where a half-finished migration moved the real one away.
    if let Some(unfinished) = migrate::unfinished_migration(&config.database_path) {
        eprintln!("diskdb: {}", unfinished);
        std::process::exit(1);
    }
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
            // An I/O error from binding says what could not be listened on
            // and how to choose something else; show it without the
            // generic prefix of its kind.
            match &e {
                diskdb::DiskDBError::Io(io) => eprintln!("diskdb: cannot listen: {}", io),
                other => eprintln!("diskdb: cannot listen: {}", other),
            }
            // Close the database, and stop its threads, before the exit
            // handlers run.
            drop(server);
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
    if let Some(addr) = bound.metrics_addr() {
        lines.push_str(&format!("listening metrics {}\n", addr));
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
        exit_immediately(1);
    });

    Ok(async move {
        let _ = shutdown.await;
    })
}

/// End the process now, with `status`, while its other threads are running.
///
/// `std::process::exit` is not safe for that: it runs the exit handlers of
/// the C++ runtime, which destroy RocksDB's global objects while the main
/// thread may be in the middle of closing the database and background
/// threads are still using it, and the process then dies of a memory fault
/// instead of exiting with `status`. `_exit` ends the process without
/// running any of them, as `kill -9` would: what was written to the
/// write-ahead log is with the operating system already, and nothing else is
/// flushed.
#[cfg(unix)]
fn exit_immediately(status: i32) -> ! {
    extern "C" {
        fn _exit(status: i32) -> !;
    }
    // SAFETY: `_exit` is async-signal-safe, takes no pointers and does not
    // return.
    unsafe { _exit(status) }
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
            // The closest there is without a platform call: see the Unix
            // `exit_immediately`.
            std::process::exit(1);
        }
    });

    Ok(async move {
        let _ = shutdown.await;
    })
}

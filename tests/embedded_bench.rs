//! Throughput of the embedded API (`diskdb::Database`): commands as function
//! calls, with no server, socket or reply formatting. Not part of the
//! default test run:
//!
//! ```bash
//! cargo test --release --test embedded_bench -- --ignored --nocapture
//! ```
//!
//! The workload is the ping-pong one of `unix_socket_bench.rs`, so the
//! numbers can be compared with the server's: one task alternates a small
//! `SET` and `GET` over 1,000 keys and waits for each result before issuing
//! the next command. The database uses the default options (`everysec`).
//! Building the command (the text, or the `Request` with its owned strings)
//! is inside the timed loop, as formatting the line is for a network client.
//! The entry points alternate within each run and the median over the runs
//! is reported.

use diskdb::protocol::Request;
use diskdb::Database;
use std::time::Instant;

const RUNS: usize = 9;
const COMMANDS: usize = 40_000;
const KEYS: usize = 1_000;

/// `Database::execute_str`: the command is parsed from text.
async fn by_text(db: &Database) -> f64 {
    let start = Instant::now();
    for i in 0..COMMANDS {
        let key = i / 2 % KEYS;
        let command = if i % 2 == 0 {
            format!("SET bench:{} value-{:08}", key, i)
        } else {
            format!("GET bench:{}", key)
        };
        std::hint::black_box(db.execute_str(&command).await.unwrap());
    }
    COMMANDS as f64 / start.elapsed().as_secs_f64()
}

/// `Database::execute`: no parsing.
async fn by_request(db: &Database) -> f64 {
    let start = Instant::now();
    for i in 0..COMMANDS {
        let key = format!("bench:{}", i / 2 % KEYS);
        let request = if i % 2 == 0 {
            Request::Set { key, value: format!("value-{:08}", i) }
        } else {
            Request::Get { key }
        };
        std::hint::black_box(db.execute(request).await.unwrap());
    }
    COMMANDS as f64 / start.elapsed().as_secs_f64()
}

/// The typed methods `Database::set` and `Database::get`.
async fn by_typed_method(db: &Database) -> f64 {
    let start = Instant::now();
    for i in 0..COMMANDS {
        let key = format!("bench:{}", i / 2 % KEYS);
        if i % 2 == 0 {
            db.set(&key, &format!("value-{:08}", i)).await.unwrap();
        } else {
            std::hint::black_box(db.get(&key).await.unwrap());
        }
    }
    COMMANDS as f64 / start.elapsed().as_secs_f64()
}

#[tokio::test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
async fn embedded_throughput() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("db")).unwrap();

    // Warm up every path and fill the key space.
    by_text(&db).await;
    by_request(&db).await;
    by_typed_method(&db).await;

    let mut results: [Vec<f64>; 3] = Default::default();
    for run in 0..RUNS {
        // Rotate which entry point goes first.
        for step in 0..3 {
            match (run + step) % 3 {
                0 => results[0].push(by_text(&db).await),
                1 => results[1].push(by_request(&db).await),
                _ => results[2].push(by_typed_method(&db).await),
            }
        }
    }

    println!(
        "build: {}; parser: {}; {} runs of {} commands; one task, default sync mode",
        if cfg!(debug_assertions) { "debug (use --release for real numbers)" } else { "release" },
        if cfg!(feature = "c_parser") { "C" } else { "Rust" },
        RUNS,
        COMMANDS,
    );
    println!("{:<28} {:>14}   (median commands/s; min..max)", "entry point", "commands/s");
    let names = ["execute_str (parsed text)", "execute (Request)", "set / get (typed)"];
    for (name, mut runs) in names.into_iter().zip(results) {
        runs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("{:<28} {:>14.0}   ({:.0}..{:.0})", name, runs[runs.len() / 2], runs[0], runs[runs.len() - 1]);
    }
}

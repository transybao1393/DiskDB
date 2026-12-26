//! Throughput of loopback TCP compared with the Unix domain socket, against
//! the real `diskdb` binary. Not part of the default test run:
//!
//! ```bash
//! cargo test --release --test unix_socket_bench -- --ignored --nocapture
//! ```
//!
//! With `--release` the binary under test is the release build. One server
//! is started with both listeners; one blocking client per transport runs
//! the two workloads below. The transports alternate within each run so
//! that drift in the machine's load affects both equally, and the median
//! over the runs is reported.
//!
//! - ping-pong: one small command is sent and its reply read before the
//!   next is sent (alternating `SET` and `GET`).
//! - pipelined: 100 commands are written at once, then their 100 replies
//!   are read.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod common;

const RUNS: usize = 9;
const PING_PONG_COMMANDS: usize = 40_000;
const PIPELINE_BATCH: usize = 100;
const PIPELINE_BATCHES: usize = 2_000;
const KEYS: usize = 1_000;

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(i: usize) -> String {
    let key = i / 2 % KEYS;
    if i % 2 == 0 {
        format!("SET bench:{} value-{:08}\n", key, i)
    } else {
        format!("GET bench:{}\n", key)
    }
}

/// Commands per second for request/response round trips.
fn ping_pong<S: Read + Write>(stream: &mut BufReader<S>) -> f64 {
    let mut reply = String::new();
    let start = Instant::now();
    for i in 0..PING_PONG_COMMANDS {
        stream.get_mut().write_all(command(i).as_bytes()).unwrap();
        reply.clear();
        assert!(stream.read_line(&mut reply).unwrap() > 0, "server closed the connection");
    }
    PING_PONG_COMMANDS as f64 / start.elapsed().as_secs_f64()
}

/// Commands per second when 100 commands are sent per write.
fn pipelined<S: Read + Write>(stream: &mut BufReader<S>) -> f64 {
    let mut batch = String::new();
    for i in 0..PIPELINE_BATCH {
        batch.push_str(&command(i));
    }
    let mut reply = String::new();
    let start = Instant::now();
    for _ in 0..PIPELINE_BATCHES {
        stream.get_mut().write_all(batch.as_bytes()).unwrap();
        for _ in 0..PIPELINE_BATCH {
            reply.clear();
            assert!(stream.read_line(&mut reply).unwrap() > 0, "server closed the connection");
        }
    }
    (PIPELINE_BATCH * PIPELINE_BATCHES) as f64 / start.elapsed().as_secs_f64()
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    values[values.len() / 2]
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn tcp_versus_unix_socket_throughput() {
    let dir = tempfile::Builder::new().prefix("dk").tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("s.sock");
    let mut server = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_diskdb"))
            .env("DISKDB_PATH", dir.path().join("db"))
            .env("DISKDB_PORT", "0")
            .env("DISKDB_UNIX_SOCKET", &socket)
            .env_remove("DISKDB_BIND")
            .env_remove("DISKDB_TCP")
            .env_remove("DISKDB_UNIX_SOCKET_PERM")
            .env_remove("DISKDB_USE_TLS")
            .env_remove("DISKDB_SYNC")
            .env_remove("DISKDB_IDLE_TIMEOUT")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let listening = common::wait_for_listeners(&mut server.0, 2, Duration::from_secs(60));

    let tcp = std::net::TcpStream::connect(listening.tcp.unwrap()).unwrap();
    tcp.set_nodelay(true).unwrap();
    let mut tcp = BufReader::new(tcp);
    let mut unix = BufReader::new(std::os::unix::net::UnixStream::connect(&socket).unwrap());

    // Warm up both paths and fill the key space.
    ping_pong(&mut tcp);
    ping_pong(&mut unix);

    let mut results: [Vec<f64>; 4] = Default::default();
    for run in 0..RUNS {
        // Alternate which transport goes first.
        if run % 2 == 0 {
            results[0].push(ping_pong(&mut tcp));
            results[1].push(ping_pong(&mut unix));
            results[2].push(pipelined(&mut tcp));
            results[3].push(pipelined(&mut unix));
        } else {
            results[1].push(ping_pong(&mut unix));
            results[0].push(ping_pong(&mut tcp));
            results[3].push(pipelined(&mut unix));
            results[2].push(pipelined(&mut tcp));
        }
    }

    let [tcp_ping, unix_ping, tcp_pipe, unix_pipe] = results.map(|mut runs| {
        let median = median(&mut runs);
        (median, runs[0], runs[runs.len() - 1])
    });
    println!(
        "build: {}; {} runs; ping-pong {} commands per run; pipelined {} x {} commands per run",
        if cfg!(debug_assertions) { "debug (use --release for real numbers)" } else { "release" },
        RUNS,
        PING_PONG_COMMANDS,
        PIPELINE_BATCHES,
        PIPELINE_BATCH,
    );
    println!("{:<12} {:>14} {:>14} {:>8}   (median commands/s; min..max)", "workload", "tcp loopback", "unix socket", "ratio");
    for (name, tcp, unix) in [("ping-pong", tcp_ping, unix_ping), ("pipelined", tcp_pipe, unix_pipe)] {
        println!(
            "{:<12} {:>14.0} {:>14.0} {:>7.2}x   (tcp {:.0}..{:.0}; unix {:.0}..{:.0})",
            name, tcp.0, unix.0, unix.0 / tcp.0, tcp.1, tcp.2, unix.1, unix.2
        );
    }
}

//! Throughput of the line protocol compared with RESP, against the real
//! `diskdb` binary over loopback TCP. Not part of the default test run:
//!
//! ```bash
//! cargo test --release --test resp_bench -- --ignored --nocapture
//! ```
//!
//! With `--release` the binary under test is the release build. One server
//! is started; one blocking client per protocol runs the two workloads
//! below with the same commands, keys and values. The protocols alternate
//! within each run so that drift in the machine's load affects both
//! equally, and the median over the runs is reported.
//!
//! - ping-pong: one small command is sent and its reply read before the
//!   next is sent (alternating `SET` and `GET`).
//! - pipelined: 100 commands are written at once, then their 100 replies
//!   are read.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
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

#[derive(Clone, Copy)]
enum Protocol {
    Line,
    Resp,
}

/// The `i`th command of the workload: `SET bench:<k> value-<i>` or `GET bench:<k>`.
fn command(protocol: Protocol, i: usize) -> Vec<u8> {
    let key = format!("bench:{}", i / 2 % KEYS);
    let value = format!("value-{:08}", i);
    let args: Vec<&str> = if i % 2 == 0 { vec!["SET", &key, &value] } else { vec!["GET", &key] };
    match protocol {
        Protocol::Line => format!("{}\n", args.join(" ")).into_bytes(),
        Protocol::Resp => {
            let mut out = format!("*{}\r\n", args.len()).into_bytes();
            for arg in args {
                out.extend_from_slice(format!("${}\r\n{}\r\n", arg.len(), arg).as_bytes());
            }
            out
        }
    }
}

/// Read one reply: a line, or for RESP a simple string or a bulk string.
fn read_reply<S: Read>(protocol: Protocol, stream: &mut BufReader<S>, line: &mut Vec<u8>) {
    line.clear();
    assert!(stream.read_until(b'\n', line).unwrap() > 0, "server closed the connection");
    if let Protocol::Resp = protocol {
        match line[0] {
            b'+' => {}
            b'$' => {
                let len: i64 = std::str::from_utf8(&line[1..line.len() - 2]).unwrap().parse().unwrap();
                if len >= 0 {
                    line.resize(len as usize + 2, 0);
                    stream.read_exact(line).unwrap();
                }
            }
            other => panic!("unexpected reply type {:?}", other as char),
        }
    }
}

/// Commands per second for request/response round trips.
fn ping_pong<S: Read + Write>(protocol: Protocol, stream: &mut BufReader<S>) -> f64 {
    let commands: Vec<Vec<u8>> = (0..PING_PONG_COMMANDS).map(|i| command(protocol, i)).collect();
    let mut reply = Vec::new();
    let start = Instant::now();
    for command in &commands {
        stream.get_mut().write_all(command).unwrap();
        read_reply(protocol, stream, &mut reply);
    }
    PING_PONG_COMMANDS as f64 / start.elapsed().as_secs_f64()
}

/// Commands per second when 100 commands are sent per write.
fn pipelined<S: Read + Write>(protocol: Protocol, stream: &mut BufReader<S>) -> f64 {
    let mut batch = Vec::new();
    for i in 0..PIPELINE_BATCH {
        batch.extend_from_slice(&command(protocol, i));
    }
    let mut reply = Vec::new();
    let start = Instant::now();
    for _ in 0..PIPELINE_BATCHES {
        stream.get_mut().write_all(&batch).unwrap();
        for _ in 0..PIPELINE_BATCH {
            read_reply(protocol, stream, &mut reply);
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
fn line_protocol_versus_resp_throughput() {
    let dir = tempfile::Builder::new().prefix("dk").tempdir_in("/tmp").unwrap();
    let mut server = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_diskdb"))
            .env("DISKDB_PATH", dir.path().join("db"))
            .env("DISKDB_PORT", "0")
            .env_remove("DISKDB_BIND")
            .env_remove("DISKDB_TCP")
            .env_remove("DISKDB_UNIX_SOCKET")
            .env_remove("DISKDB_USE_TLS")
            .env_remove("DISKDB_PASSWORD")
            .env_remove("DISKDB_PASSWORD_FILE")
            .env_remove("DISKDB_SYNC")
            .env_remove("DISKDB_IDLE_TIMEOUT")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let port = common::wait_for_tcp_port(&mut server.0, Duration::from_secs(60));

    let connect = || {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_nodelay(true).unwrap();
        BufReader::new(stream)
    };
    let mut line = connect();
    let mut resp = connect();

    // Warm up both paths and fill the key space.
    ping_pong(Protocol::Line, &mut line);
    ping_pong(Protocol::Resp, &mut resp);

    let mut results: [Vec<f64>; 4] = Default::default();
    for run in 0..RUNS {
        // Alternate which protocol goes first.
        if run % 2 == 0 {
            results[0].push(ping_pong(Protocol::Line, &mut line));
            results[1].push(ping_pong(Protocol::Resp, &mut resp));
            results[2].push(pipelined(Protocol::Line, &mut line));
            results[3].push(pipelined(Protocol::Resp, &mut resp));
        } else {
            results[1].push(ping_pong(Protocol::Resp, &mut resp));
            results[0].push(ping_pong(Protocol::Line, &mut line));
            results[3].push(pipelined(Protocol::Resp, &mut resp));
            results[2].push(pipelined(Protocol::Line, &mut line));
        }
    }

    let [line_ping, resp_ping, line_pipe, resp_pipe] = results.map(|mut runs| {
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
    println!("{:<12} {:>14} {:>14} {:>8}   (median commands/s; min..max)", "workload", "line protocol", "RESP", "ratio");
    for (name, line, resp) in [("ping-pong", line_ping, resp_ping), ("pipelined", line_pipe, resp_pipe)] {
        println!(
            "{:<12} {:>14.0} {:>14.0} {:>7.2}x   (line {:.0}..{:.0}; RESP {:.0}..{:.0})",
            name, line.0, resp.0, resp.0 / line.0, line.1, line.2, resp.1, resp.2
        );
    }
}

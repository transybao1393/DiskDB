//! Key expiry in a running server, with the real clock.
//!
//! - both servers, in the test process: the commands over both wire
//!   protocols, the sweeper that the server starts and stops, `INFO` and
//!   the metrics;
//! - the `diskdb` binary: the sweeper settings, expiry times after a
//!   `kill -9`, a database as the first format-2 release wrote it, and
//!   `diskdb check` and `diskdb migrate` on databases with expiry times.
//!
//! The clock is real here, so nothing asserts how long anything takes:
//! times to live are either hours, or a fraction of a second followed by
//! polling with a long deadline. `tests/expiry_test.rs` has the exact
//! rules, on a clock the test moves.

mod common;

use common::wire::{bulk, ok, start_with, Client, Value, KINDS};
use diskdb::storage::format::{FormatMarker, FORMAT_MARKER_KEY};
use diskdb::storage::migrate::refuse::RefusalReason;
use diskdb::storage::migrate::{migrate, MigrateOptions, MigrationStatus};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

/// Upper bound for what should happen promptly; only reached when
/// something is broken.
const DEADLINE: Duration = Duration::from_secs(60);
const HOUR_MS: i64 = 3_600_000;

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

/// The fields of an `INFO` reply.
async fn info(client: &mut Client, section: &str) -> HashMap<String, String> {
    client
        .call(&["INFO", section])
        .await
        .text()
        .lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

async fn number(client: &mut Client, section: &str, field: &str) -> i64 {
    let fields = info(client, section).await;
    fields.get(field).unwrap_or_else(|| panic!("INFO {} has no {}: {:?}", section, field, fields)).parse().unwrap()
}

/// Ask until `done` says the reply is the one waited for.
async fn poll(client: &mut Client, args: &[&str], what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let started = Instant::now();
    loop {
        let reply = client.call(args).await;
        if done(&reply) {
            return reply;
        }
        assert!(started.elapsed() < DEADLINE, "{}: {:?} still replies {:?}", what, args, reply);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn poll_info(client: &mut Client, field: &str, at_least: i64) -> i64 {
    let started = Instant::now();
    loop {
        let value = number(client, "expiry", field).await;
        if value >= at_least {
            return value;
        }
        assert!(started.elapsed() < DEADLINE, "{} is still {} and not {}", field, value, at_least);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn marker(format_version: u32, min_reader_version: u32) -> FormatMarker {
    FormatMarker { format_version, min_reader_version }
}

/// The marker stored in the database at `path`, which must be closed.
fn stored_marker(path: &Path) -> FormatMarker {
    let raw = rocksdb::DB::open_for_read_only(&rocksdb::Options::default(), path, false).unwrap();
    FormatMarker::decode(&raw.get(FORMAT_MARKER_KEY).unwrap().expect("the database has no marker")).unwrap()
}

// ---------------------------------------------------------------------------
// Both servers, in the test process
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_servers_take_the_expiry_commands_in_both_protocols() {
    for kind in KINDS {
        let context = format!("{:?}", kind);
        // No sweeper: what is asserted below is the commands alone.
        let server = start_with(kind, 2, None, |config| config.expire_sweep_interval_ms = 0).await;
        let mut c = server.connect().await;
        assert_eq!(info(&mut c, "expiry").await["expire_sweeper"], "off", "{}", context);

        // RESP.
        assert_eq!(c.call(&["SET", "k", "v", "EX", "3600"]).await, ok(), "{}", context);
        let ttl = c.call(&["TTL", "k"]).await.int();
        assert!((3590..=3600).contains(&ttl), "{}: TTL {}", context, ttl);
        let pttl = c.call(&["PTTL", "k"]).await.int();
        assert!(pttl > HOUR_MS - 10_000 && pttl <= HOUR_MS, "{}: PTTL {}", context, pttl);
        let at = c.call(&["PEXPIRETIME", "k"]).await.int();
        assert!((at - now_ms() - HOUR_MS).abs() < 10_000, "{}: PEXPIRETIME {}", context, at);
        assert_eq!(c.call(&["EXPIRETIME", "k"]).await, Value::Int((at + 500) / 1000), "{}", context);
        assert_eq!(c.call(&["EXPIRE", "k", "7200", "GT"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["EXPIRE", "k", "60", "GT"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["PEXPIRE", "k", "60000", "NX"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["PERSIST", "k"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["TTL", "k"]).await, Value::Int(-1), "{}", context);
        let at = (now_ms() + 2 * HOUR_MS).to_string();
        assert_eq!(c.call(&["PEXPIREAT", "k", &at]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["PEXPIRETIME", "k"]).await.text_or_int(), at, "{}", context);
        assert_eq!(c.call(&["EXPIREAT", "k", "1"]).await, Value::Int(1), "{}: a time long past", context);
        assert_eq!(c.call(&["GET", "k"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["TTL", "k"]).await, Value::Int(-2), "{}", context);

        assert_eq!(c.call(&["SETEX", "s", "3600", "a value"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["PSETEX", "p", "3600000", "v"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["GETEX", "s", "PERSIST"]).await, bulk("a value"), "{}", context);
        assert_eq!(c.call(&["TTL", "s"]).await, Value::Int(-1), "{}", context);
        assert_eq!(c.call(&["GETEX", "s", "PX", "7200000"]).await, bulk("a value"), "{}", context);
        assert!(c.call(&["PTTL", "s"]).await.int() > HOUR_MS, "{}", context);
        assert_eq!(c.call(&["GETDEL", "p"]).await, bulk("v"), "{}", context);
        assert_eq!(c.call(&["GETDEL", "p"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["SET", "s", "kept", "KEEPTTL"]).await, ok(), "{}", context);
        assert!(c.call(&["PTTL", "s"]).await.int() > HOUR_MS, "{}", context);
        assert_eq!(c.call(&["SET", "s", "other", "XX", "GET", "PX", "60000"]).await, bulk("kept"), "{}", context);
        let pttl = c.call(&["PTTL", "s"]).await.int();
        assert!(pttl > 0 && pttl <= 60_000, "{}: {}", context, pttl);

        // The errors, as Redis words them.
        for (args, error) in [
            (&["SET", "k", "v", "EX", "0"][..], "ERR invalid expire time in 'set' command"),
            (&["SET", "k", "v", "EX", "10", "PX", "10"], "ERR syntax error"),
            (&["SET", "k", "v", "EX", "ten"], "ERR value is not an integer or out of range"),
            (&["SETEX", "k", "-1", "v"], "ERR invalid expire time in 'setex' command"),
            (&["PSETEX", "k", "0", "v"], "ERR invalid expire time in 'psetex' command"),
            (&["GETEX", "k", "EX", "0"], "ERR invalid expire time in 'getex' command"),
            (&["EXPIRE", "k", "9223372036854775807"], "ERR invalid expire time in 'expire' command"),
            (&["EXPIRE", "k", "10", "NX", "XX"], "ERR NX and XX, GT or LT options at the same time are not compatible"),
            (&["EXPIRE", "k", "10", "GT", "LT"], "ERR GT and LT options at the same time are not compatible"),
            (&["EXPIRE", "k", "10", "EVER"], "ERR Unsupported option EVER"),
            (&["EXPIRE", "k"], "ERR wrong number of arguments for 'expire' command"),
            (&["TTL"], "ERR wrong number of arguments for 'ttl' command"),
            (&["PERSIST", "a", "b"], "ERR wrong number of arguments for 'persist' command"),
            (&["GETDEL"], "ERR wrong number of arguments for 'getdel' command"),
        ] {
            assert_eq!(c.call(args).await.error(), error, "{}: {:?}", context, args);
        }
        assert_eq!(c.call(&["RPUSH", "l", "a"]).await, Value::Int(1), "{}", context);
        assert!(c.call(&["GETEX", "l", "EX", "10"]).await.error().starts_with("WRONGTYPE"), "{}", context);
        assert!(c.call(&["GETDEL", "l"]).await.error().starts_with("WRONGTYPE"), "{}", context);

        // The line protocol, on a connection of its own.
        let mut t = server.connect_silently().await;
        assert_eq!(t.line("SETEX line 3600 a value with spaces").await, "OK", "{}", context);
        assert_eq!(t.line("GET line").await, "a value with spaces", "{}", context);
        let ttl: i64 = t.line("TTL line").await.parse().unwrap();
        assert!((3590..=3600).contains(&ttl), "{}: {}", context, ttl);
        assert_eq!(t.line("EXPIRE line 7200 GT").await, "1", "{}", context);
        assert_eq!(t.line("PERSIST line").await, "1", "{}", context);
        assert_eq!(t.line("PTTL line").await, "-1", "{}", context);
        assert_eq!(t.line("EXPIRETIME line").await, "-1", "{}", context);
        assert_eq!(t.line("PTTL missing").await, "-2", "{}", context);
        assert_eq!(t.line("PSETEX line 3600000 v").await, "OK", "{}", context);
        assert_eq!(t.line("GETEX line PERSIST").await, "v", "{}", context);
        assert_eq!(t.line("GETDEL line").await, "v", "{}", context);
        assert_eq!(t.line("EXISTS line").await, "0", "{}", context);
        assert!(t.line("EXPIRE line").await.starts_with("ERROR"), "{}", context);
        assert_eq!(t.line("PEXPIRE s 0").await, "1", "{}", context);
        assert_eq!(t.line("EXISTS s").await, "0", "{}", context);

        // Each command is counted under its own name.
        let commands = info(&mut c, "commandstats").await;
        for name in ["setex", "psetex", "getex", "getdel", "expire", "pexpire", "expireat", "pexpireat", "ttl", "pttl", "expiretime", "pexpiretime", "persist"] {
            assert!(commands.contains_key(&format!("cmdstat_{}", name)), "{}: no cmdstat_{} in {:?}", context, name, commands.keys());
        }
        assert!(server.storage.check().unwrap().unwrap().problems.is_empty(), "{}", context);
        server.shut_down().await;
    }
}

trait TextOrInt {
    fn text_or_int(&self) -> String;
}

impl TextOrInt for Value {
    fn text_or_int(&self) -> String {
        match self {
            Value::Int(value) => value.to_string(),
            other => other.text(),
        }
    }
}

/// Fill the server with keys of every type that expire in a moment, and
/// keys that do not.
async fn short_lived_keys(c: &mut Client, ttl_ms: &str, context: &str) -> i64 {
    let members: Vec<String> = (0..300).map(|i| format!("member-{:03}", i)).collect();
    let with = |head: &[&str], pairs: bool| -> Vec<String> {
        let mut args: Vec<String> = head.iter().map(|part| part.to_string()).collect();
        for (i, member) in members.iter().enumerate() {
            if pairs {
                args.push(i.to_string());
            }
            args.push(member.clone());
        }
        args
    };
    let commands = [with(&["RPUSH", "list"], false), with(&["SADD", "set"], false), with(&["HSET", "hash"], true), with(&["ZADD", "zset"], true)];
    for args in &commands {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        assert_eq!(c.call(&args).await, Value::Int(300), "{}", context);
    }
    for i in 0..300 {
        let id = format!("{}-0", i + 1);
        assert_eq!(c.call(&["XADD", "stream", &id, "f", "v"]).await, bulk(&id), "{}", context);
    }
    assert_eq!(c.call(&["JSON.SET", "json", "$", "{\"a\":1}"]).await, ok(), "{}", context);
    assert_eq!(c.call(&["SET", "string", "v"]).await, ok(), "{}", context);
    let short = ["list", "set", "hash", "zset", "stream", "json", "string"];
    assert_eq!(c.call(&["SET", "stays", "v"]).await, ok(), "{}", context);
    assert_eq!(c.call(&["SET", "long", "v", "EX", "3600"]).await, ok(), "{}", context);
    for key in short {
        assert_eq!(c.call(&["PEXPIRE", key, ttl_ms]).await, Value::Int(1), "{}: {}", context, key);
    }
    short.len() as i64
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_server_sweeps_expired_keys_and_stops_sweeping_when_it_shuts_down() {
    for kind in KINDS {
        let context = format!("{:?}", kind);
        let server = start_with(kind, 2, None, |config| {
            config.expire_sweep_interval_ms = 20;
            config.expire_sweep_budget = 3;
            config.metrics_port = Some(0);
        })
        .await;
        let mut c = server.connect().await;
        let fields = info(&mut c, "expiry").await;
        assert_eq!(fields["expire_sweeper"], "on", "{}", context);
        assert_eq!((fields["expire_sweep_interval_ms"].as_str(), fields["expire_sweep_budget"].as_str()), ("20", "3"), "{}", context);
        assert_eq!(fields["expired_keys"], "0", "{}", context);

        let short = short_lived_keys(&mut c, "300", &context).await;
        // Gone for every reader once the time has passed, whether or not
        // the sweeper has come by.
        poll(&mut c, &["EXISTS", "list", "set", "hash", "zset", "stream", "json", "string"], &context, |reply| *reply == Value::Int(0)).await;
        assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(2), "{}", context);
        assert_eq!(c.call(&["LLEN", "list"]).await, Value::Int(0), "{}", context);
        // And removed by the sweeper, which counts each one.
        assert_eq!(poll_info(&mut c, "expired_keys", short).await, short, "{}", context);
        assert_eq!(number(&mut c, "stats", "expired_keys").await, short, "{}", context);
        assert!(number(&mut c, "expiry", "expire_sweep_runs").await > 0, "{}", context);
        assert_eq!(number(&mut c, "expiry", "expire_sweep_errors").await, 0, "{}", context);
        assert_eq!(number(&mut c, "expiry", "expire_sweep_skipped_clock_jumps").await, 0, "{}", context);
        poll_info(&mut c, "keys_with_expiry_at_last_pass", 1).await;
        let report = server.storage.check().unwrap().unwrap();
        assert!(report.problems.is_empty(), "{}: {:?}", context, report.problems);
        assert_eq!((report.headers, report.elements, report.directory_records), (2, 0, 0), "{}: something is left", context);
        assert_eq!(c.call(&["GET", "stays"]).await, bulk("v"), "{}", context);
        let ttl = c.call(&["TTL", "long"]).await.int();
        assert!((3500..=3600).contains(&ttl), "{}: {}", context, ttl);

        // The metrics endpoint has the same numbers.
        let metrics = http_get(server.metrics_addr.unwrap(), "/metrics").await;
        for line in [format!("diskdb_expired_keys_total {}", short), "diskdb_expire_sweeper_enabled 1".to_string(), "diskdb_expire_sweep_errors_total 0".to_string()] {
            assert!(metrics.contains(&format!("\n{}\n", line)), "{}: {:?} is not in the metrics", context, line);
        }

        // Shutdown stops the sweeper: the server's shutdown returns, and
        // the database can be opened again at once.
        let executor = server.executor.clone();
        drop(c);
        server.shut_down().await;
        assert_eq!(executor.metrics().expiry_stats().sweeper_interval_ms, 0, "{}: the sweeper is still registered", context);
        let runs = executor.metrics().expiry_stats().sweep_runs;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(executor.metrics().expiry_stats().sweep_runs, runs, "{}: the sweeper ran after the shutdown", context);
    }
}

async fn http_get(addr: SocketAddr, path: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(format!("GET {} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n", path).as_bytes()).await.unwrap();
    let mut body = String::new();
    tokio::time::timeout(DEADLINE, stream.read_to_string(&mut body)).await.expect("the metrics endpoint did not answer").unwrap();
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_format_1_server_has_no_sweeper_and_says_why_expiry_is_refused() {
    for kind in KINDS {
        let context = format!("{:?}", kind);
        let server = start_with(kind, 1, None, |config| config.expire_sweep_interval_ms = 20).await;
        let mut c = server.connect().await;
        assert_eq!(info(&mut c, "expiry").await["expire_sweeper"], "off", "{}", context);
        assert_eq!(c.call(&["SET", "k", "v"]).await, ok(), "{}", context);
        let error = c.call(&["EXPIRE", "k", "10"]).await;
        assert_eq!(
            error.error(),
            "ERR EXPIRE is not supported by this database: key expiry needs storage format 2 and this database is in storage \
             format 1 (`diskdb migrate --to 2` converts it)",
            "{}",
            context
        );
        assert!(c.call(&["SETEX", "k", "10", "v"]).await.error().starts_with("ERR SETEX is not supported"), "{}", context);
        assert_eq!(c.call(&["TTL", "k"]).await, Value::Int(-1), "{}", context);
        assert_eq!(c.call(&["PTTL", "missing"]).await, Value::Int(-2), "{}", context);
        assert_eq!(c.call(&["PERSIST", "k"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["GETEX", "k"]).await, bulk("v"), "{}", context);
        assert_eq!(c.call(&["GETDEL", "k"]).await, bulk("v"), "{}", context);
        assert_eq!(c.call(&["EXISTS", "k"]).await, Value::Int(0), "{}", context);
        let mut t = server.connect_silently().await;
        assert!(t.line("PEXPIRE k 10").await.starts_with("ERROR"), "{}", context);
        assert_eq!(t.line("TTL k").await, "-2", "{}", context);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// The binary
// ---------------------------------------------------------------------------

/// A `diskdb` server process, killed when dropped.
struct Process {
    child: Child,
    addr: SocketAddr,
}

impl Process {
    fn start(path: &Path, settings: &[(&str, &str)]) -> Process {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("DISKDB_") {
                command.env_remove(name);
            }
        }
        command
            .env("DISKDB_PATH", path)
            .env("DISKDB_PORT", "0")
            .env("DISKDB_BIND", "127.0.0.1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (name, value) in settings {
            command.env(name, value);
        }
        // Owned from the start, so the child is killed if waiting for the
        // port panics.
        let mut process = Process { child: command.spawn().unwrap(), addr: "127.0.0.1:0".parse().unwrap() };
        let port = common::wait_for_tcp_port(&mut process.child, DEADLINE);
        process.addr = SocketAddr::from(([127, 0, 0, 1], port));
        process
    }

    async fn connect(&self) -> Client {
        let mut client = Client::connect(self.addr).await;
        assert_eq!(client.call(&["PING"]).await, Value::Simple("PONG".to_string()));
        client
    }

    /// SIGKILL: no shutdown code runs.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    /// SIGTERM, and wait for the server to shut down by itself.
    fn terminate(mut self) {
        let status = Command::new("kill").arg("-TERM").arg(self.child.id().to_string()).status().unwrap();
        assert!(status.success(), "kill -TERM failed");
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "the server exited with {}", status);
                return;
            }
            assert!(started.elapsed() < DEADLINE, "the server did not shut down");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn cli(arguments: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("DISKDB_") {
            command.env_remove(name);
        }
    }
    command.args(arguments).env_remove("RUST_LOG").stdin(Stdio::null()).output().unwrap()
}

/// `diskdb check` finds nothing wrong with the database at `path`.
fn assert_check_is_clean(path: &Path, context: &str) {
    let output = cli(&["check", "--path", path.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0), "{}: {:?}", context, output);
    assert!(output.stdout.is_empty(), "{}: {:?}", context, output);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_binary_expires_keys_on_the_real_clock() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    let server = Process::start(&path, &[("DISKDB_EXPIRE_SWEEP_INTERVAL_MS", "20"), ("DISKDB_EXPIRE_SWEEP_BUDGET", "50")]);
    let mut c = server.connect().await;
    let fields = info(&mut c, "expiry").await;
    assert_eq!(fields["expire_sweeper"], "on");
    assert_eq!((fields["expire_sweep_interval_ms"].as_str(), fields["expire_sweep_budget"].as_str()), ("20", "50"));

    let short = short_lived_keys(&mut c, "300", "the binary").await;
    assert_eq!(c.call(&["SET", "px", "v", "PX", "200"]).await, ok());
    assert_eq!(c.call(&["PSETEX", "psetex", "200", "v"]).await, ok());
    let short = short + 2;
    poll(&mut c, &["EXISTS", "px", "psetex", "hash", "string", "stream"], "the short-lived keys", |reply| *reply == Value::Int(0)).await;
    assert_eq!(c.call(&["GET", "px"]).await, Value::Nil);
    assert_eq!(c.call(&["TTL", "px"]).await, Value::Int(-2));
    assert_eq!(poll_info(&mut c, "expired_keys", short).await, short);
    assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(2));
    assert_eq!(c.call(&["GET", "stays"]).await, bulk("v"));
    let ttl = c.call(&["TTL", "long"]).await.int();
    assert!((3500..=3600).contains(&ttl), "TTL {}", ttl);
    assert_eq!(number(&mut c, "expiry", "expire_sweep_skipped_clock_jumps").await, 0);
    drop(c);
    // A clean shutdown with the sweeper running, and the database is whole.
    server.terminate();
    assert_check_is_clean(&path, "after the sweeper");
    assert_eq!(stored_marker(&path), marker(3, 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sweeper_settings_of_the_binary_turn_it_off() {
    for settings in [[("DISKDB_EXPIRE_SWEEP_INTERVAL_MS", "0")], [("DISKDB_EXPIRE_SWEEP_BUDGET", "0")]] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        let server = Process::start(&path, &settings);
        let mut c = server.connect().await;
        assert_eq!(info(&mut c, "expiry").await["expire_sweeper"], "off", "{:?}", settings);
        // Without a sweeper a key still expires for everyone who asks.
        assert_eq!(c.call(&["SET", "k", "v", "PX", "100"]).await, ok());
        poll(&mut c, &["GET", "k"], "the key", |reply| *reply == Value::Nil).await;
        assert_eq!(number(&mut c, "expiry", "expired_keys").await, 0);
        assert_eq!(number(&mut c, "expiry", "expire_sweep_runs").await, 0);
        drop(c);
        server.terminate();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expiry_times_survive_kill_9() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    // Every write is on disk before its reply is sent.
    let settings = [("DISKDB_SYNC", "always"), ("DISKDB_INLINE_MAX_ENTRIES", "8")];
    let server = Process::start(&path, &settings);
    let mut c = server.connect().await;
    let mut expected: Vec<(String, i64)> = Vec::new();
    let base = now_ms() + HOUR_MS;
    // Every way of storing a time, on every type, small and per element.
    assert_eq!(c.call(&["SET", "set-ex", "v", "EX", "3600"]).await, ok());
    assert_eq!(c.call(&["SET", "set-pxat", "v", "PXAT", &(base + 1).to_string()]).await, ok());
    assert_eq!(c.call(&["SETEX", "setex", "7200", "v"]).await, ok());
    assert_eq!(c.call(&["PSETEX", "psetex", "7200000", "v"]).await, ok());
    assert_eq!(c.call(&["SET", "getex", "v"]).await, ok());
    assert_eq!(c.call(&["GETEX", "getex", "PXAT", &(base + 2).to_string()]).await, bulk("v"));
    for (index, kind) in ["list", "set", "hash", "zset", "stream", "json"].into_iter().enumerate() {
        for size in [2usize, 40] {
            let key = format!("{}-{}", kind, size);
            for i in 0..size {
                let item = format!("item-{:02}", i);
                let id = format!("{}-0", i + 1);
                let args: Vec<&str> = match kind {
                    "list" => vec!["RPUSH", &key, &item],
                    "set" => vec!["SADD", &key, &item],
                    "hash" => vec!["HSET", &key, &item, "v"],
                    "zset" => vec!["ZADD", &key, "1", &item],
                    "stream" => vec!["XADD", &key, &id, "f", "v"],
                    _ => vec!["JSON.SET", &key, "$", "{\"a\":[1,2,3]}"],
                };
                assert!(!matches!(c.call(&args).await, Value::Error(_)), "{:?}", args);
            }
            let at = base + 100 + (index * 100 + size) as i64;
            assert_eq!(c.call(&["PEXPIREAT", &key, &at.to_string()]).await, Value::Int(1), "{}", key);
            // A write after the time was set, which must carry it along.
            if kind == "list" {
                assert_eq!(c.call(&["RPUSH", &key, "one more"]).await, Value::Int(size as i64 + 1));
            }
        }
    }
    assert_eq!(c.call(&["SET", "persisted", "v", "EX", "3600"]).await, ok());
    assert_eq!(c.call(&["PERSIST", "persisted"]).await, Value::Int(1));
    assert_eq!(c.call(&["SET", "cleared", "v", "EX", "3600"]).await, ok());
    assert_eq!(c.call(&["SET", "cleared", "w"]).await, ok());
    assert_eq!(c.call(&["SET", "deleted", "v"]).await, ok());
    assert_eq!(c.call(&["EXPIRE", "deleted", "-1"]).await, Value::Int(1));
    let keys: Vec<String> = ["set-ex", "set-pxat", "setex", "psetex", "getex", "persisted", "cleared", "deleted"]
        .into_iter()
        .map(str::to_string)
        .chain(["list", "set", "hash", "zset", "stream", "json"].into_iter().flat_map(|kind| [format!("{}-2", kind), format!("{}-40", kind)]))
        .collect();
    for key in &keys {
        expected.push((key.clone(), c.call(&["PEXPIRETIME", key]).await.int()));
    }
    assert_eq!(expected.iter().filter(|(_, at)| *at > 0).count(), 5 + 12);
    assert_eq!(expected.iter().find(|(key, _)| key == "set-pxat").unwrap().1, base + 1);
    let size = c.call(&["DBSIZE"]).await;
    drop(c);
    server.kill();

    assert_check_is_clean(&path, "after kill -9");
    assert_eq!(stored_marker(&path), marker(3, 2), "the marker is in the batch of the first expiry time");
    let server = Process::start(&path, &settings);
    let mut c = server.connect().await;
    for (key, at) in &expected {
        assert_eq!(c.call(&["PEXPIRETIME", key]).await, Value::Int(*at), "{} after the restart", key);
    }
    assert_eq!(c.call(&["DBSIZE"]).await, size);
    assert_eq!(c.call(&["LLEN", "list-40"]).await, Value::Int(41));
    assert_eq!(c.call(&["HLEN", "hash-40"]).await, Value::Int(40));
    assert_eq!(c.call(&["GET", "cleared"]).await, bulk("w"));
    assert_eq!(c.call(&["EXISTS", "deleted"]).await, Value::Int(0));
    // Again, this time killed straight after times that have passed.
    for key in ["list-40", "hash-40", "set-ex"] {
        assert_eq!(c.call(&["PEXPIREAT", key, "1"]).await, Value::Int(1), "{}", key);
    }
    drop(c);
    server.kill();
    assert_check_is_clean(&path, "after the second kill -9");
    let server = Process::start(&path, &settings);
    let mut c = server.connect().await;
    assert_eq!(c.call(&["EXISTS", "list-40", "hash-40", "set-ex"]).await, Value::Int(0));
    assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(size.int() - 3));
    drop(c);
    server.terminate();
    assert_check_is_clean(&path, "at the end");
}

/// A header record of storage format 2 with an expiry time: the type and
/// encoding byte, the flags byte with the expiry bit, the time, the body.
/// These bytes are the layout of the first format-2 release, which this
/// release must read as they are.
fn record_with_expiry(kind: u8, expiry_ms: u64, body: &[u8]) -> Vec<u8> {
    [&[kind, 0x01][..], &expiry_ms.to_be_bytes(), body].concat()
}

/// One inline value of every type, as bytes.
fn records_of_every_type(prefix: &str, expiry_ms: u64) -> Vec<(String, &'static str, Vec<u8>)> {
    let record = |name: &str, kind_name: &'static str, kind: u8, body: &[u8]| {
        (format!("{}-{}", prefix, name), kind_name, record_with_expiry(kind, expiry_ms, body))
    };
    vec![
        record("string", "string", 0x10, b"5"),
        record("list", "list", 0x21, &[0x02, 0x01, b'a', 0x01, b'b']),
        record("set", "set", 0x31, &[0x02, 0x01, b'a', 0x01, b'b']),
        record("hash", "hash", 0x41, &[0x01, 0x01, b'f', 0x01, b'v']),
        record("zset", "zset", 0x51, &[0x01, 0xbf, 0xf0, 0, 0, 0, 0, 0, 0, 0x01, b'm']),
        record("json", "json", 0x60, b"{}"),
        record("stream", "stream", 0x71, &[0x01, 0x03, b'5', b'-', b'0', 0x01, 0x01, b'f', 0x01, b'v']),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_database_of_the_first_format_2_release_opens_with_its_expiry_times() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    // A database as version 3.0.0 made it: marked (2, 2). That release had
    // no command that stored an expiry time, but its format has the field,
    // and its readers honour it; the records are planted as bytes.
    {
        let server = Process::start(&path, &[("DISKDB_EXPIRE_SWEEP_INTERVAL_MS", "0")]);
        let mut c = server.connect().await;
        assert_eq!(c.call(&["SET", "plain", "v"]).await, ok());
        assert_eq!(c.call(&["RPUSH", "plain-list", "a", "b"]).await, Value::Int(2));
        drop(c);
        server.terminate();
    }
    assert_eq!(stored_marker(&path), marker(2, 2), "a database without expiry times is marked as 3.0.0 marked it");
    let later = (now_ms() + HOUR_MS) as u64;
    {
        let raw = rocksdb::DB::open_default(&path).unwrap();
        for (key, _, record) in records_of_every_type("past", 1000).into_iter().chain(records_of_every_type("later", later)) {
            raw.put(key.as_bytes(), record).unwrap();
        }
        raw.flush().unwrap();
    }
    assert_eq!(stored_marker(&path), marker(2, 2));
    assert_check_is_clean(&path, "with planted expiry times");

    // No sweeper first: the expired keys are hidden and still stored.
    let server = Process::start(&path, &[("DISKDB_EXPIRE_SWEEP_INTERVAL_MS", "0")]);
    let mut c = server.connect().await;
    assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(2 + 7));
    for (key, kind, _) in records_of_every_type("past", 0) {
        assert_eq!(c.call(&["EXISTS", &key]).await, Value::Int(0), "{}", key);
        assert_eq!(c.call(&["TYPE", &key]).await.text(), "none", "{}", key);
        assert_eq!(c.call(&["TTL", &key]).await, Value::Int(-2), "{}", key);
        let later_key = key.replace("past", "later");
        assert_eq!(c.call(&["TYPE", &later_key]).await.text(), kind, "{}", later_key);
        assert_eq!(c.call(&["PEXPIRETIME", &later_key]).await, Value::Int(later as i64), "{}", later_key);
    }
    assert_eq!(c.call(&["GET", "past-string"]).await, Value::Nil);
    assert_eq!(c.call(&["GET", "later-string"]).await, bulk("5"));
    assert_eq!(c.call(&["LRANGE", "past-list", "0", "-1"]).await, Value::Array(vec![]));
    assert_eq!(c.call(&["LRANGE", "later-list", "0", "-1"]).await, common::wire::bulks(&["a", "b"]));
    assert_eq!(c.call(&["HGET", "later-hash", "f"]).await, bulk("v"));
    assert_eq!(c.call(&["MGET", "past-string", "later-string", "plain"]).await, common::wire::maybe_bulks(&[None, Some("5"), Some("v")]));
    drop(c);
    server.terminate();
    // Reading stored nothing: the marker is as it was.
    assert_eq!(stored_marker(&path), marker(2, 2));
    assert_check_is_clean(&path, "after serving it");

    // With the sweeper: the expired keys are removed, the others stay.
    let server = Process::start(&path, &[("DISKDB_EXPIRE_SWEEP_INTERVAL_MS", "20")]);
    let mut c = server.connect().await;
    assert_eq!(poll_info(&mut c, "expired_keys", 7).await, 7);
    assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(9));
    assert_eq!(c.call(&["TTL", "plain"]).await, Value::Int(-1));
    // A write to a value with a time keeps the time, and that first stored
    // time marks the database.
    assert_eq!(c.call(&["RPUSH", "later-list", "c"]).await, Value::Int(3));
    assert_eq!(c.call(&["PEXPIRETIME", "later-list"]).await, Value::Int(later as i64));
    drop(c);
    server.terminate();
    assert_eq!(stored_marker(&path), marker(3, 2));
    assert_check_is_clean(&path, "after the sweeper");
    let raw = rocksdb::DB::open_for_read_only(&rocksdb::Options::default(), &path, false).unwrap();
    for (key, _, record) in records_of_every_type("past", 1000) {
        assert_eq!(raw.get(key.as_bytes()).unwrap(), None, "{} was not removed", key);
        let later_key = key.replace("past", "later");
        if later_key != "later-list" {
            let later_record = [&record[..2], &later.to_be_bytes(), &record[10..]].concat();
            assert_eq!(raw.get(later_key.as_bytes()).unwrap(), Some(later_record), "{} was rewritten", later_key);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_and_migrate_know_a_database_with_expiry_times() {
    let dir = TempDir::new().unwrap();
    let path: PathBuf = dir.path().join("db");
    let server = Process::start(&path, &[("DISKDB_EXPIRE_SWEEP_INTERVAL_MS", "0"), ("DISKDB_INLINE_MAX_ENTRIES", "8")]);
    let mut c = server.connect().await;
    assert_eq!(c.call(&["SET", "plain", "v"]).await, ok());
    assert_eq!(c.call(&["SET", "live", "v", "EX", "3600"]).await, ok());
    assert_eq!(c.call(&["SET", "dead", "v", "PX", "50"]).await, ok());
    for i in 0..40 {
        assert_eq!(c.call(&["SADD", "dead-set", &format!("member-{}", i)]).await, Value::Int(1));
        assert_eq!(c.call(&["HSET", "live-hash", &format!("field-{}", i), "v"]).await, Value::Int(1));
    }
    assert_eq!(c.call(&["PEXPIRE", "dead-set", "50"]).await, Value::Int(1));
    assert_eq!(c.call(&["EXPIRE", "live-hash", "3600"]).await, Value::Int(1));
    let live_at = c.call(&["PEXPIRETIME", "live"]).await.int() as u64;
    poll(&mut c, &["EXISTS", "dead", "dead-set"], "the short-lived keys", |reply| *reply == Value::Int(0)).await;
    drop(c);
    server.terminate();
    assert_eq!(stored_marker(&path), marker(3, 2));

    // `diskdb check`: expired records that nothing has removed are not
    // damage, and the checker removes nothing.
    assert_check_is_clean(&path, "with expired keys");
    assert_check_is_clean(&path, "a second time");

    // Format 1 cannot hold a time: the keys that have one are named, and
    // the expired ones are not among them.
    let checked = migrate(&path, &MigrateOptions { check_only: true, ..MigrateOptions::to(1) }).unwrap();
    assert_eq!(checked.status, MigrationStatus::Refused);
    assert_eq!(checked.source_format, Some(2));
    let refused: Vec<String> = checked.refusals.iter().map(|refusal| String::from_utf8_lossy(&refusal.key).into_owned()).collect();
    assert_eq!(refused, ["live", "live-hash"]);
    assert_eq!(checked.refusals[0].reasons, vec![RefusalReason::Expiry { expiry_ms: live_at }]);
    let output = cli(&["migrate", "--to", "1", "--path", path.to_str().unwrap()]);
    assert_ne!(output.status.code(), Some(0), "{:?}", output);
    assert_eq!(stored_marker(&path), marker(3, 2), "a refused migration changes nothing");
    // It is in the newest layout already.
    assert_eq!(migrate(&path, &MigrateOptions::to(2)).unwrap().status, MigrationStatus::AlreadyInFormat);
    assert_eq!(stored_marker(&path), marker(3, 2));

    // With the times taken away it migrates, without the expired keys.
    let server = Process::start(&path, &[("DISKDB_EXPIRE_SWEEP_INTERVAL_MS", "0")]);
    let mut c = server.connect().await;
    assert_eq!(c.call(&["PERSIST", "live"]).await, Value::Int(1));
    assert_eq!(c.call(&["PERSIST", "live-hash"]).await, Value::Int(1));
    drop(c);
    server.terminate();
    assert_eq!(stored_marker(&path), marker(3, 2), "once marked, a database stays marked");
    let report = migrate(&path, &MigrateOptions::to(1)).unwrap();
    assert_eq!((report.status, report.digest.keys), (MigrationStatus::Migrated, 3));
    assert_eq!(stored_marker(&path), marker(1, 1));
    // And back: a database that never held a time in this layout is (2, 2).
    let report = migrate(&path, &MigrateOptions::to(2)).unwrap();
    assert_eq!((report.status, report.digest.keys), (MigrationStatus::Migrated, 3));
    assert_eq!(stored_marker(&path), marker(2, 2));
    assert_check_is_clean(&path, "after migrating there and back");
    let server = Process::start(&path, &[]);
    let mut c = server.connect().await;
    assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(3));
    assert_eq!(c.call(&["HLEN", "live-hash"]).await, Value::Int(40));
    assert_eq!(c.call(&["TTL", "live"]).await, Value::Int(-1));
    drop(c);
    server.terminate();
}

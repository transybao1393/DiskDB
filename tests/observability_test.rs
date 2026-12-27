//! What the server tells about itself: the sections of `INFO`, the slow log
//! and the metrics endpoint. Everything is checked on both servers.

mod common;

use common::wire::{bulk, ok, start, start_with, Client, Kind, Running, Value, KINDS};
use diskdb::commands::CommandExecutor;
use diskdb::protocol::Request;
use diskdb::storage::rocksdb_storage::RocksDBStorage;
use diskdb::{Config, DiskDBError, OptimizedServer, Server};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const PASSWORD: &str = "a-password-nobody-may-see";

/// The sections of an `INFO` text: title to its `key: value` lines.
fn sections(info: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current = None;
    for line in info.split("\r\n") {
        if let Some(title) = line.strip_prefix("# ") {
            assert!(sections.insert(title.to_string(), BTreeMap::new()).is_none(), "section {} twice", title);
            current = Some(title.to_string());
        } else if !line.is_empty() {
            let (key, value) = line.split_once(':').unwrap_or_else(|| panic!("not a key:value line: {:?}", line));
            let section = sections.get_mut(current.as_ref().expect("a line before any section")).unwrap();
            assert!(section.insert(key.to_string(), value.to_string()).is_none(), "{} twice", key);
        }
    }
    assert!(!info.contains('\n') || info.contains("\r\n"), "lines must end in CRLF");
    assert_eq!(info.matches('\n').count(), info.matches("\r\n").count(), "a bare line feed in {:?}", info);
    sections
}

async fn info(c: &mut Client, section: Option<&str>) -> BTreeMap<String, BTreeMap<String, String>> {
    let reply = match section {
        Some(section) => c.call(&["INFO", section]).await,
        None => c.call(&["INFO"]).await,
    };
    sections(&reply.text())
}

fn number(section: &BTreeMap<String, String>, key: &str) -> u64 {
    section
        .get(key)
        .unwrap_or_else(|| panic!("no {} in {:?}", key, section))
        .parse()
        .unwrap_or_else(|_| panic!("{} is not a number: {:?}", key, section[key]))
}

/// `calls`, `usec` and `failed_calls` of a `cmdstat_` line.
fn cmdstat(stats: &BTreeMap<String, String>, command: &str) -> (u64, u64, u64) {
    let line = stats.get(&format!("cmdstat_{}", command)).unwrap_or_else(|| panic!("no cmdstat_{} in {:?}", command, stats));
    let fields: BTreeMap<&str, &str> = line.split(',').map(|field| field.split_once('=').unwrap()).collect();
    let per_call: f64 = fields["usec_per_call"].parse().unwrap();
    let (calls, usec): (u64, u64) = (fields["calls"].parse().unwrap(), fields["usec"].parse().unwrap());
    assert!((per_call - usec as f64 / calls as f64).abs() < 0.01, "{}", line);
    (calls, usec, fields["failed_calls"].parse().unwrap())
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

#[tokio::test]
async fn info_has_real_sections_in_the_redis_format() {
    for kind in KINDS {
        for format in [1, 2] {
            let context = format!("{:?} format {}", kind, format);
            let server = start_with(kind, format, None, |config| config.max_connections = 77).await;
            let mut c = server.connect().await;
            let all = info(&mut c, None).await;
            assert_eq!(
                all.keys().map(String::as_str).collect::<Vec<_>>(),
                ["Clients", "Commandstats", "Expiry", "Memory", "Persistence", "Server", "Stats", "Storage", "Transactions"],
                "{}",
                context
            );

            let s = &all["Server"];
            assert_eq!(s["server"], "diskdb", "{}", context);
            assert_eq!(s["version"], env!("CARGO_PKG_VERSION"), "{}", context);
            assert_eq!(number(s, "process_id"), u64::from(std::process::id()), "{}", context);
            assert!(number(s, "uptime_in_seconds") < 600, "{}", context);
            assert_eq!(s["engine"], "rocksdb", "{}", context);
            assert_eq!(number(s, "storage_format"), u64::from(format), "{}", context);
            assert_eq!(s["sync_mode"], "everysec", "{}", context);
            assert_eq!(number(s, "tcp_port"), u64::from(server.addr.port()), "{}", context);
            assert_eq!(s["bind_address"], "127.0.0.1", "{}", context);
            assert_eq!(s["unix_socket"], "", "{}", context);
            assert_eq!(s["tls"], "0", "{}", context);
            assert_eq!(s["metrics_port"], "0", "{}: no metrics endpoint was asked for", context);

            let clients = &all["Clients"];
            assert_eq!(number(clients, "connected_clients"), 1, "{}", context);
            assert_eq!(number(clients, "maxclients"), 77, "{}", context);
            assert_eq!(number(clients, "rejected_connections"), 0, "{}", context);

            let rss = number(&all["Memory"], "used_memory_rss");
            if cfg!(any(target_os = "linux", target_os = "macos")) {
                assert!(rss > 1 << 20 && rss < 1 << 40, "{}: {}", context, rss);
            }
            assert!(all["Memory"].contains_key("used_memory_rss_human"), "{}", context);

            let p = &all["Persistence"];
            assert_eq!(p["sync_mode"], "everysec", "{}", context);
            for key in ["wal_seconds_since_last_sync", "wal_last_sync_time", "wal_unsynced_writes", "wal_syncs", "wal_sync_failures"] {
                assert!(p.contains_key(key), "{}: no {}", context, key);
            }
            assert_eq!(p["last_backup_status"], "none", "{}", context);
            assert_eq!(number(p, "last_backup_time"), 0, "{}", context);
            assert_eq!(number(p, "backups_completed"), 0, "{}", context);

            let stats = &all["Stats"];
            assert_eq!(number(stats, "total_connections_received"), 1, "{}", context);
            // The PING of `connect`; this INFO is counted when it is done.
            assert_eq!(number(stats, "total_commands_processed"), 1, "{}", context);
            assert_eq!(number(stats, "total_error_replies"), 0, "{}", context);
            assert_eq!(number(stats, "slowlog_threshold_ms"), 10, "{}: the default", context);
            for key in ["instantaneous_ops_per_sec", "latency_p50_usec", "latency_p99_usec", "latency_p999_usec", "slowlog_len"] {
                number(stats, key);
            }

            let storage = &all["Storage"];
            assert_eq!(storage["engine"], "rocksdb", "{}", context);
            for key in [
                "rocksdb_estimated_keys",
                "rocksdb_sst_files_bytes",
                "rocksdb_memtable_bytes",
                "rocksdb_pending_compaction_bytes",
                "rocksdb_write_stopped",
                "rocksdb_delayed_write_rate",
                "rocksdb_level0_files",
                "rocksdb_background_errors",
            ] {
                number(storage, key);
            }
            assert_eq!(number(storage, "rocksdb_write_stopped"), 0, "{}", context);
            assert_eq!(number(storage, "rocksdb_background_errors"), 0, "{}", context);

            // One section at a time, in any case; Redis's names for "all".
            for (asked, title) in [("server", "Server"), ("CLIENTS", "Clients"), ("Stats", "Stats"), ("storage", "Storage"), ("EXPIRY", "Expiry"), ("Transactions", "Transactions")] {
                let one = info(&mut c, Some(asked)).await;
                assert_eq!(one.keys().collect::<Vec<_>>(), [title], "{}", context);
                assert_eq!(one[title].keys().collect::<Vec<_>>(), all[title].keys().collect::<Vec<_>>(), "{}", context);
            }
            assert_eq!(info(&mut c, Some("keyspace")).await.keys().collect::<Vec<_>>(), ["Storage"], "{}", context);
            for everything in ["all", "default", "everything", "ALL"] {
                assert_eq!(info(&mut c, Some(everything)).await.len(), 9, "{}", context);
            }
            assert_eq!(c.call(&["INFO", "no-such-section"]).await, bulk(""), "{}", context);
            assert!(matches!(c.call(&["INFO", "server", "stats"]).await, Value::Error(_)), "{}", context);

            // Over the line protocol the same text is printed.
            let lines = c.lines("INFO clients", 4).await;
            assert_eq!(lines[0], "# Clients\r", "{}", context);
            assert_eq!(lines[1], "connected_clients:1\r", "{}", context);
            drop(c);
            server.shut_down().await;
        }
    }
}

#[tokio::test]
async fn info_counts_commands_errors_and_connections() {
    for kind in KINDS {
        let context = format!("{:?}", kind);
        let server = start_with(kind, 2, None, |config| config.max_connections = 3).await;
        let mut c = server.connect().await;
        for i in 0..5 {
            assert_eq!(c.call(&["SET", &format!("k{}", i), "v"]).await, ok(), "{}", context);
        }
        assert_eq!(c.call(&["GET", "k0"]).await, bulk("v"), "{}", context);
        assert_eq!(c.call(&["GET", "missing"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["RPUSH", "list", "a"]).await, Value::Int(1), "{}", context);
        // Two failed commands, and three replies that are errors of no
        // command: an unknown command, a wrong argument count, a bad line.
        assert!(matches!(c.call(&["GET", "list"]).await, Value::Error(_)), "{}", context);
        assert!(matches!(c.call(&["INCR", "k1"]).await, Value::Error(_)), "{}", context);
        assert!(matches!(c.call(&["NOSUCHCOMMAND"]).await, Value::Error(_)), "{}", context);
        assert!(matches!(c.call(&["GET"]).await, Value::Error(_)), "{}", context);
        assert!(c.line("GET").await.starts_with("ERROR: "), "{}", context);
        // The forms of one command are counted as that command.
        assert_eq!(c.call(&["SET", "k0", "w", "XX", "GET"]).await, bulk("v"), "{}", context);
        assert_eq!(c.call(&["HSET", "h", "a", "1"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["HSET", "h", "b", "2", "c", "3"]).await, Value::Int(2), "{}", context);
        assert_eq!(c.line("JSON.SET j $ {\"a\":1}").await, "OK", "{}", context);

        let all = info(&mut c, None).await;
        let stats = &all["Commandstats"];
        assert_eq!(cmdstat(stats, "set").0, 6, "{}", context);
        assert_eq!((cmdstat(stats, "get").0, cmdstat(stats, "get").2), (3, 1), "{}", context);
        assert_eq!(cmdstat(stats, "rpush"), (1, cmdstat(stats, "rpush").1, 0), "{}", context);
        assert_eq!((cmdstat(stats, "incr").0, cmdstat(stats, "incr").2), (1, 1), "{}", context);
        assert_eq!(cmdstat(stats, "hset").0, 2, "{}", context);
        assert_eq!(cmdstat(stats, "json.set").0, 1, "{}", context);
        assert_eq!(cmdstat(stats, "ping").0, 1, "{}", context);
        assert!(cmdstat(stats, "set").1 > 0, "{}: six SETs took no time at all", context);
        assert!(!stats.contains_key("cmdstat_del"), "{}: a command that was never called is not listed", context);
        assert!(!stats.contains_key("cmdstat_info"), "{}: this is the first INFO", context);
        assert_eq!(number(&all["Stats"], "total_commands_processed"), 6 + 3 + 1 + 1 + 2 + 1 + 1, "{}", context);
        assert_eq!(number(&all["Stats"], "total_error_replies"), 5, "{}", context);
        assert!(number(&all["Stats"], "latency_p50_usec") > 0, "{}", context);
        assert!(number(&all["Stats"], "latency_p50_usec") <= number(&all["Stats"], "latency_p999_usec"), "{}", context);
        // Only the commands, in the section of that name.
        let only = info(&mut c, Some("commandstats")).await;
        assert_eq!(cmdstat(&only["Commandstats"], "info").0, 1, "{}", context);
        // The section of the storage has the format's name for the engine.
        assert!(number(&info(&mut c, Some("storage")).await["Storage"], "rocksdb_memtable_bytes") > 0, "{}", context);

        // Connections: three fit, the fourth is turned away.
        let mut second = server.connect().await;
        let third = server.connect().await;
        assert_eq!(number(&info(&mut second, Some("clients")).await["Clients"], "connected_clients"), 3, "{}", context);
        let mut fourth = server.connect_silently().await;
        assert_eq!(fourth.read().await, None, "{}: the fourth connection was not closed", context);
        let all = info(&mut c, None).await;
        assert_eq!(number(&all["Clients"], "connected_clients"), 3, "{}", context);
        assert_eq!(number(&all["Clients"], "maxclients"), 3, "{}", context);
        assert_eq!(number(&all["Clients"], "rejected_connections"), 1, "{}", context);
        assert_eq!(number(&all["Stats"], "rejected_connections"), 1, "{}", context);
        assert_eq!(number(&all["Stats"], "total_connections_received"), 4, "{}", context);
        drop(third);
        drop(second);
        // The count falls when the server has noticed.
        let mut left = 3;
        for _ in 0..500 {
            left = number(&info(&mut c, Some("clients")).await["Clients"], "connected_clients");
            if left == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(left, 1, "{}", context);
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn info_reports_backups_and_wal_syncs() {
    for kind in KINDS {
        let context = format!("{:?}", kind);
        let server = start(kind, 2).await;
        let mut c = server.connect().await;
        assert_eq!(c.call(&["SET", "k", "v"]).await, ok(), "{}", context);
        let before = unix_now();
        assert!(c.call(&["BACKUP", "first"]).await.text().ends_with("first"), "{}", context);
        // A name in use is refused before anything is written: not a
        // failed backup.
        assert!(matches!(c.call(&["BACKUP", "first"]).await, Value::Error(_)), "{}", context);
        let p = &info(&mut c, Some("persistence")).await["Persistence"];
        assert_eq!(p["last_backup_status"], "ok", "{}", context);
        assert!((before..=unix_now()).contains(&number(p, "last_backup_time")), "{}: {:?}", context, p);
        assert_eq!((number(p, "backups_completed"), number(p, "backups_failed")), (1, 0), "{}", context);
        assert_eq!(p["backup_in_progress"], "0", "{}", context);

        // The background sync runs about once a second after a write.
        let mut synced = None;
        for _ in 0..600 {
            let p = info(&mut c, Some("persistence")).await["Persistence"].clone();
            if number(&p, "wal_syncs") > 0 && p["wal_unsynced_writes"] == "0" {
                synced = Some(p);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let p = synced.unwrap_or_else(|| panic!("{}: the write-ahead log was never synced", context));
        assert!((before..=unix_now()).contains(&number(&p, "wal_last_sync_time")), "{}: {:?}", context, p);
        assert!(p["wal_seconds_since_last_sync"].parse::<i64>().unwrap() >= 0, "{}", context);
        assert_eq!(number(&p, "wal_sync_failures"), 0, "{}", context);
        drop(c);
        server.shut_down().await;

        // The other sync modes have no background sync to report.
        let server = start_with(kind, 2, None, |config| config.sync_mode = diskdb::config::SyncMode::Always).await;
        let mut c = server.connect().await;
        let all = info(&mut c, None).await;
        assert_eq!(all["Server"]["sync_mode"], "always", "{}", context);
        assert_eq!(all["Persistence"]["sync_mode"], "always", "{}", context);
        assert!(!all["Persistence"].contains_key("wal_syncs"), "{}", context);
        drop(c);
        server.shut_down().await;
    }
}

/// Make every command that touches the disk a slow one. Called after a
/// connection was answered, when the server has applied its own setting.
fn everything_is_slow(server: &Running) {
    server.executor.metrics().set_slowlog_threshold(Duration::from_micros(1));
}

/// The parts of one `SLOWLOG GET` entry.
fn slow_entry(entry: &Value) -> (i64, i64, i64, Vec<String>) {
    let parts = entry.items();
    assert_eq!(parts.len(), 6, "an entry has six parts, as in Redis: {:?}", entry);
    assert_eq!((&parts[4], &parts[5]), (&bulk(""), &bulk("")), "no client address or name is kept");
    (parts[0].int(), parts[1].int(), parts[2].int(), parts[3].items().iter().map(Value::text).collect())
}

#[tokio::test]
async fn the_slow_log_keeps_slow_commands_in_the_shapes_of_redis() {
    for kind in KINDS {
        let context = format!("{:?}", kind);
        let server = start(kind, 2).await;
        let mut c = server.connect().await;
        assert_eq!(c.call(&["SLOWLOG", "LEN"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["SLOWLOG", "GET"]).await, Value::Array(vec![]), "{}", context);
        assert_eq!(c.call(&["SLOWLOG", "RESET"]).await, ok(), "{}", context);

        everything_is_slow(&server);
        let before = unix_now() as i64;
        assert_eq!(c.call(&["SET", "first", "1"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["RPUSH", "list", "a", "b"]).await, Value::Int(2), "{}", context);
        assert_eq!(c.line("HSET hash field value").await, "1", "{}", context);
        // Refused by the storage: slow or not, it took its time.
        assert!(matches!(c.call(&["SET", "\0reserved", "v"]).await, Value::Error(_)), "{}", context);

        let reply = c.call(&["SLOWLOG", "GET"]).await;
        let entries: Vec<_> = reply.items().iter().map(slow_entry).collect();
        // Newest first. The commands that never reach the disk may or may
        // not have taken a microsecond; the writes did.
        let writes: Vec<&(i64, i64, i64, Vec<String>)> =
            entries.iter().filter(|entry| ["RPUSH", "HSET"].contains(&entry.3[0].as_str()) || entry.3[1] == "first").collect();
        assert_eq!(
            writes.iter().map(|entry| entry.3.join(" ")).collect::<Vec<_>>(),
            ["HSET hash field value", "RPUSH list a b", "SET first 1"],
            "{}: {:?}",
            context,
            entries
        );
        for pair in entries.windows(2) {
            assert!(pair[0].0 > pair[1].0, "{}: IDs must fall: {:?}", context, entries);
        }
        for (_, time, micros, _) in &entries {
            assert!((before..=unix_now() as i64).contains(time), "{}: {:?}", context, entries);
            assert!(*micros >= 1 && *micros < 60_000_000, "{}: {:?}", context, entries);
        }
        let len = c.call(&["SLOWLOG", "LEN"]).await.int();
        assert!(len >= entries.len() as i64, "{}", context);
        assert!(c.line("SLOWLOG LEN").await.parse::<i64>().unwrap() >= len, "{}", context);

        // A count; a negative one means all, as in Redis.
        assert_eq!(c.call(&["SLOWLOG", "GET", "2"]).await.items().len(), 2, "{}", context);
        assert_eq!(c.call(&["SLOWLOG", "GET", "0"]).await, Value::Array(vec![]), "{}", context);
        assert!(c.call(&["slowlog", "get", "-1"]).await.items().len() >= 3, "{}", context);
        for args in [&["SLOWLOG"][..], &["SLOWLOG", "GET", "x"], &["SLOWLOG", "PURGE"], &["SLOWLOG", "LEN", "1"]] {
            assert!(matches!(c.call(args).await, Value::Error(_)), "{}: {:?}", context, args);
        }

        // Long arguments are cut short and many are summed up.
        assert_eq!(c.call(&["SLOWLOG", "RESET"]).await, ok(), "{}", context);
        let long = "x".repeat(1000);
        assert_eq!(c.call(&["SET", "long", &long]).await, ok(), "{}", context);
        let values: Vec<String> = (0..40).map(|i| format!("value{}", i)).collect();
        let mut args = vec!["RPUSH", "many"];
        args.extend(values.iter().map(String::as_str));
        assert_eq!(c.call(&args).await, Value::Int(40), "{}", context);
        let reply = c.call(&["SLOWLOG", "GET"]).await;
        let entries: Vec<_> = reply.items().iter().map(slow_entry).collect();
        let rpush = entries.iter().find(|entry| entry.3[0] == "RPUSH").expect("no RPUSH entry");
        assert_eq!(rpush.3.len(), 9, "{}: {:?}", context, rpush);
        assert_eq!(rpush.3[..3], ["RPUSH", "many", "value0"], "{}", context);
        assert_eq!(rpush.3[8], "... (34 more arguments)", "{}", context);
        let set = entries.iter().find(|entry| entry.3[0] == "SET").expect("no SET entry");
        assert_eq!(set.3, ["SET".to_string(), "long".to_string(), format!("{}... (936 more bytes)", "x".repeat(64))], "{}", context);

        // A ring of 128: the oldest entries go.
        assert_eq!(c.call(&["SLOWLOG", "RESET"]).await, ok(), "{}", context);
        // With a threshold this low the RESET itself may be the one entry.
        assert!(c.call(&["SLOWLOG", "LEN"]).await.int() <= 1, "{}", context);
        for i in 0..140 {
            assert_eq!(c.call(&["SET", &format!("ring{}", i), "v"]).await, ok(), "{}", context);
        }
        assert_eq!(c.call(&["SLOWLOG", "LEN"]).await, Value::Int(128), "{}", context);
        assert_eq!(c.call(&["SLOWLOG", "GET"]).await.items().len(), 10, "{}: ten unless a count is given", context);
        assert_eq!(c.call(&["SLOWLOG", "GET", "1000"]).await.items().len(), 128, "{}", context);
        let reply = c.call(&["SLOWLOG", "GET", "-1"]).await;
        assert_eq!(reply.items().len(), 128, "{}", context);
        // The newest entries. Each of the four SLOWLOG commands since the
        // last SET may have been slow itself, so the SET is within five.
        let newest: Vec<_> = reply.items()[..5].iter().map(slow_entry).collect();
        assert!(newest.iter().any(|entry| entry.3 == ["SET", "ring139", "v"]), "{}: {:?}", context, newest);
        let stats = &info(&mut c, Some("stats")).await["Stats"];
        assert_eq!(number(stats, "slowlog_len"), 128, "{}", context);
        assert!(number(stats, "slow_commands") >= 140 + 5, "{}: {:?}", context, stats);
        // Over the line protocol an entry is printed item by item. Only
        // the one SET is slow here.
        let never = Duration::from_secs(3600);
        server.executor.metrics().set_slowlog_threshold(never);
        assert_eq!(c.call(&["SLOWLOG", "RESET"]).await, ok(), "{}", context);
        everything_is_slow(&server);
        assert_eq!(c.call(&["SET", "printed", "v"]).await, ok(), "{}", context);
        server.executor.metrics().set_slowlog_threshold(never);
        let lines = c.lines("SLOWLOG GET 1", 8).await;
        assert_eq!(lines[3..], ["SET", "printed", "v", "", ""], "{}: {:?}", context, lines);
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn the_slow_log_threshold_is_a_setting() {
    for kind in KINDS {
        let context = format!("{:?}", kind);
        // Off: nothing is kept however slow.
        let server = start_with(kind, 2, None, |config| config.slowlog_ms = 0).await;
        let mut c = server.connect().await;
        assert_eq!(number(&info(&mut c, Some("stats")).await["Stats"], "slowlog_threshold_ms"), 0, "{}", context);
        assert_eq!(server.executor.metrics().slowlog_threshold(), Duration::ZERO, "{}", context);
        let members: Vec<String> = (0..20_000).map(|i| format!("member{}", i)).collect();
        let mut args = vec!["SADD", "big"];
        args.extend(members.iter().map(String::as_str));
        assert_eq!(c.call(&args).await, Value::Int(20_000), "{}", context);
        assert_eq!(c.call(&["SLOWLOG", "LEN"]).await, Value::Int(0), "{}", context);
        drop(c);
        server.shut_down().await;

        // A threshold nothing here reaches.
        let server = start_with(kind, 2, None, |config| config.slowlog_ms = 3_600_000).await;
        let mut c = server.connect().await;
        assert_eq!(number(&info(&mut c, Some("stats")).await["Stats"], "slowlog_threshold_ms"), 3_600_000, "{}", context);
        assert_eq!(c.call(&["SET", "k", "v"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["SLOWLOG", "LEN"]).await, Value::Int(0), "{}", context);
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn the_slow_log_never_holds_a_password() {
    for kind in KINDS {
        let context = format!("{:?}", kind);
        let server = start_with(kind, 2, Some(PASSWORD), |_| {}).await;
        let mut c = server.connect_silently().await;
        // Wait for the server's own setting before changing it.
        assert!(matches!(c.call(&["PING"]).await, Value::Error(_)), "{}", context);
        everything_is_slow(&server);
        assert!(matches!(c.call(&["AUTH", "a-wrong-password"]).await, Value::Error(_)), "{}", context);
        assert_eq!(c.call(&["AUTH", PASSWORD]).await, ok(), "{}", context);
        assert_eq!(c.call(&["AUTH", "default", PASSWORD]).await, ok(), "{}", context);
        assert!(matches!(c.call(&["HELLO", "2", "AUTH", "default", PASSWORD]).await, Value::Array(_)), "{}", context);
        assert_eq!(c.line(&format!("AUTH {}", PASSWORD)).await, "OK", "{}", context);
        // A password is an argument like any other to these.
        assert_eq!(c.call(&["SET", "k", "v"]).await, ok(), "{}", context);
        // An embedded AUTH reaches the executor, which refuses it.
        let request = Request::Auth { username: None, password: diskdb::Password::new(PASSWORD) };
        assert!(matches!(server.executor.execute(request).await, Ok(diskdb::protocol::Response::Error(_))), "{}", context);
        let request =
            Request::Hello { version: Some(2), auth: Some(("default".to_string(), diskdb::Password::new(PASSWORD))) };
        let _ = server.executor.execute(request).await;

        let reply = c.call(&["SLOWLOG", "GET", "-1"]).await;
        let shown = format!("{:?}", reply.items().iter().map(slow_entry).collect::<Vec<_>>());
        assert!(shown.contains("\"SET\", \"k\", \"v\""), "{}: {}", context, shown);
        assert!(!shown.contains(PASSWORD) && !shown.contains("a-wrong-password"), "{}: {}", context, shown);
        let all = c.call(&["INFO"]).await.text();
        assert!(!all.contains(PASSWORD), "{}", context);
        // The attempts are counted, by name only.
        let stats = &sections(&all)["Commandstats"];
        assert_eq!((cmdstat(stats, "auth").0, cmdstat(stats, "auth").2), (5, 2), "{}", context);
        assert_eq!(cmdstat(stats, "hello").0, 2, "{}", context);
        // The PING before AUTH was an error reply of no command.
        assert!(!stats.contains_key("cmdstat_ping"), "{}", context);
        assert_eq!(number(&sections(&all)["Stats"], "total_error_replies"), 1 + 2 + 1, "{}", context);
        drop(c);
        server.shut_down().await;
    }
}

/// One HTTP request to the metrics endpoint: the status line, the headers
/// and the body.
async fn http(addr: SocketAddr, request: &str) -> (String, String, String) {
    let mut stream = TcpStream::connect(addr).await.expect("cannot connect to the metrics endpoint");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    tokio::time::timeout(common::wire::DEADLINE, stream.read_to_end(&mut reply))
        .await
        .expect("the metrics endpoint did not close the connection")
        .unwrap();
    let reply = String::from_utf8(reply).expect("the reply is not UTF-8");
    let (head, body) = reply.split_once("\r\n\r\n").unwrap_or_else(|| panic!("no end of headers in {:?}", reply));
    let (status, headers) = head.split_once("\r\n").unwrap_or((head, ""));
    (status.to_string(), headers.to_string(), body.to_string())
}

async fn scrape(addr: SocketAddr) -> String {
    let (status, headers, body) = http(addr, "GET /metrics HTTP/1.1\r\nHost: localhost\r\nAccept: */*\r\n\r\n").await;
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert!(headers.contains("Content-Type: text/plain; version=0.0.4"), "{}", headers);
    assert!(headers.contains(&format!("Content-Length: {}", body.len())), "{} for {} bytes", headers, body.len());
    assert!(headers.contains("Connection: close"), "{}", headers);
    body
}

/// The value of a sample without labels, or with exactly these labels.
fn sample(body: &str, name: &str) -> f64 {
    let line = body
        .lines()
        .find(|line| line.split(' ').next() == Some(name))
        .unwrap_or_else(|| panic!("no sample {} in:\n{}", name, body));
    line.rsplit(' ').next().unwrap().parse().unwrap_or_else(|_| panic!("not a number: {}", line))
}

#[tokio::test]
async fn the_metrics_endpoint_serves_prometheus_text_without_keys_or_values() {
    for kind in KINDS {
        let context = format!("{:?}", kind);
        // With a password: the endpoint does not ask for it.
        let server = start_with(kind, 2, Some(PASSWORD), |config| config.metrics_port = Some(0)).await;
        let metrics = server.metrics_addr.expect("no metrics endpoint");
        assert_eq!(metrics.ip(), server.addr.ip(), "{}: the endpoint is on the server's address", context);
        assert_ne!(metrics.port(), server.addr.port(), "{}", context);

        let mut c = server.connect_silently().await;
        assert_eq!(c.call(&["AUTH", PASSWORD]).await, ok(), "{}", context);
        everything_is_slow(&server);
        for i in 0..3 {
            assert_eq!(c.call(&["SET", &format!("secret-key-name-{}", i), "secret-value-content"]).await, ok(), "{}", context);
        }
        assert_eq!(c.call(&["GET", "secret-key-name-0"]).await, bulk("secret-value-content"), "{}", context);
        assert_eq!(c.call(&["HSET", "secret-hash-name", "secret-field-name", "v"]).await, Value::Int(1), "{}", context);
        assert!(matches!(c.call(&["GET", "secret-hash-name"]).await, Value::Error(_)), "{}", context);
        assert!(c.call(&["SLOWLOG", "LEN"]).await.int() >= 4, "{}: the slow log has the keys", context);
        assert_eq!(number(&info(&mut c, Some("server")).await["Server"], "metrics_port"), u64::from(metrics.port()), "{}", context);

        let body = scrape(metrics).await;
        // The exposition format: every sample line is `name[{labels}] value`
        // and every metric has its HELP and TYPE first.
        let mut declared = std::collections::BTreeSet::new();
        for line in body.lines() {
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                let (name, kind) = rest.split_once(' ').unwrap();
                assert!(["counter", "gauge", "histogram"].contains(&kind), "{}", line);
                assert!(declared.insert(name.to_string()), "{} is declared twice", name);
            } else if !line.starts_with("# HELP ") {
                let (name, value) = line.rsplit_once(' ').unwrap_or_else(|| panic!("not a sample: {:?}", line));
                value.parse::<f64>().unwrap_or_else(|_| panic!("not a number in {:?}", line));
                let family = name.split('{').next().unwrap();
                let family = ["_bucket", "_sum", "_count"]
                    .iter()
                    .find_map(|suffix| family.strip_suffix(suffix).filter(|base| declared.contains(*base)))
                    .unwrap_or(family);
                assert!(declared.contains(family), "{} has no TYPE line before it", line);
                assert!(family.starts_with("diskdb_"), "{}", line);
            }
        }
        assert!(body.ends_with('\n'), "{}", context);

        assert_eq!(sample(&body, "diskdb_command_calls_total{cmd=\"set\"}"), 3.0, "{}", context);
        assert_eq!(sample(&body, "diskdb_command_calls_total{cmd=\"get\"}"), 2.0, "{}", context);
        assert_eq!(sample(&body, "diskdb_command_errors_total{cmd=\"get\"}"), 1.0, "{}", context);
        assert_eq!(sample(&body, "diskdb_command_calls_total{cmd=\"auth\"}"), 1.0, "{}", context);
        assert!(sample(&body, "diskdb_command_seconds_total{cmd=\"set\"}") > 0.0, "{}", context);
        assert_eq!(sample(&body, "diskdb_connected_clients"), 1.0, "{}", context);
        assert_eq!(sample(&body, "diskdb_max_clients"), 1000.0, "{}", context);
        assert_eq!(sample(&body, "diskdb_connections_received_total"), 1.0, "{}", context);
        assert_eq!(sample(&body, "diskdb_connections_rejected_total"), 0.0, "{}", context);
        assert_eq!(sample(&body, "diskdb_error_replies_total"), 1.0, "{}", context);
        let processed = sample(&body, "diskdb_commands_processed_total");
        assert_eq!(processed, 9.0, "{}: AUTH, 3 SET, 2 GET, HSET, SLOWLOG, INFO", context);
        assert_eq!(sample(&body, "diskdb_command_duration_seconds_count"), processed - 1.0, "{}: AUTH is not timed", context);
        assert_eq!(sample(&body, "diskdb_command_duration_seconds_bucket{le=\"+Inf\"}"), processed - 1.0, "{}", context);
        assert!(sample(&body, "diskdb_slow_commands_total") >= 4.0, "{}", context);
        assert!(sample(&body, "diskdb_rocksdb_memtable_bytes") > 0.0, "{}", context);
        assert_eq!(sample(&body, "diskdb_rocksdb_write_stopped"), 0.0, "{}", context);
        assert_eq!(sample(&body, "diskdb_last_backup_success"), 1.0, "{}", context);
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(sample(&body, "diskdb_process_resident_memory_bytes") > 1e6, "{}", context);
        }
        let labels = format!("version=\"{}\",engine=\"rocksdb\",storage_format=\"2\",sync_mode=\"everysec\"", env!("CARGO_PKG_VERSION"));
        assert_eq!(sample(&body, &format!("diskdb_info{{{}}}", labels)), 1.0, "{}", context);
        // The buckets of the histogram are cumulative.
        let buckets: Vec<f64> = body
            .lines()
            .filter(|line| line.starts_with("diskdb_command_duration_seconds_bucket"))
            .map(|line| line.rsplit(' ').next().unwrap().parse().unwrap())
            .collect();
        assert!(buckets.len() > 20 && buckets.windows(2).all(|pair| pair[0] <= pair[1]), "{}: {:?}", context, buckets);

        // Nothing a client stored, and nothing secret, is in there: the
        // endpoint is open to whoever can reach the port.
        for secret in ["secret-key-name", "secret-value-content", "secret-hash-name", "secret-field-name", PASSWORD] {
            assert!(!body.contains(secret), "{}: the metrics show {:?}", context, secret);
        }

        // Counters move.
        assert_eq!(c.call(&["SET", "k", "v"]).await, ok(), "{}", context);
        assert_eq!(sample(&scrape(metrics).await, "diskdb_command_calls_total{cmd=\"set\"}"), 4.0, "{}", context);

        // The little HTTP it speaks.
        let (status, _, body) = http(metrics, "GET /metrics?format=text HTTP/1.0\r\n\r\n").await;
        assert!(status.ends_with("200 OK") && body.contains("diskdb_uptime_seconds"), "{}", context);
        let (status, headers, body) = http(metrics, "HEAD /metrics HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(status.ends_with("200 OK") && body.is_empty() && headers.contains("Content-Length: "), "{}", context);
        for path in ["/", "/metrics/", "/metricsx", "/info", "/secret-key-name-0"] {
            let (status, _, body) = http(metrics, &format!("GET {} HTTP/1.1\r\nHost: x\r\n\r\n", path)).await;
            assert_eq!(status, "HTTP/1.1 404 Not Found", "{}: {}", context, path);
            assert!(!body.contains("diskdb_"), "{}", context);
        }
        let (status, headers, _) = http(metrics, "POST /metrics HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n").await;
        assert_eq!(status, "HTTP/1.1 405 Method Not Allowed", "{}", context);
        assert!(headers.contains("Allow: GET, HEAD"), "{}", context);
        // Not HTTP: a database command sent to the wrong port.
        let (status, _, _) = http(metrics, "PING\r\n\r\n").await;
        assert_eq!(status, "HTTP/1.1 400 Bad Request", "{}", context);
        let (status, _, _) = http(metrics, &format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(20_000))).await;
        assert_eq!(status, "HTTP/1.1 400 Bad Request", "{}: a request without end", context);
        // The database port does not speak HTTP, and the metrics port does
        // not speak the database's protocols.
        let mut wrong = Client::connect(metrics).await;
        wrong.send(b"*1\r\n$4\r\nPING\r\n").await;
        // A client that never finishes its request is given up on; others
        // are served meanwhile.
        let idle = TcpStream::connect(metrics).await.unwrap();
        assert!(scrape(metrics).await.contains("diskdb_uptime_seconds"), "{}", context);
        drop(idle);
        drop(wrong);

        // The endpoint ends with the server.
        drop(c);
        server.shut_down().await;
        assert!(TcpStream::connect(metrics).await.is_err(), "{}: the metrics port is still open", context);
    }
}

#[tokio::test]
async fn a_metrics_port_that_cannot_be_had_stops_the_server_from_binding() {
    for kind in KINDS {
        let dir = TempDir::new().unwrap();
        let storage = Arc::new(RocksDBStorage::new(dir.path().join("db")).unwrap());
        let executor = Arc::new(CommandExecutor::new(storage));
        let bind = |config: Config| {
            let executor = executor.clone();
            async move {
                match kind {
                    Kind::Basic => Server::with_executor(config, executor).unwrap().bind().await.map(|bound| bound.metrics_addr()),
                    Kind::Optimized => {
                        OptimizedServer::with_executor(config, executor).unwrap().bind().await.map(|bound| bound.metrics_addr())
                    }
                }
            }
        };

        // In use by someone else.
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        let config = Config { server_port: 0, metrics_port: Some(port), ..Config::default() };
        match bind(config).await {
            Err(DiskDBError::Config(message)) => {
                assert!(message.contains("DISKDB_METRICS_PORT") && message.contains(&port.to_string()), "{:?}: {}", kind, message)
            }
            other => panic!("{:?}: bound anyway: {:?}", kind, other.map_err(|e| e.to_string())),
        }

        // The same as the server's port.
        drop(taken);
        let config = Config { server_port: port, metrics_port: Some(port), ..Config::default() };
        match bind(config).await {
            Err(DiskDBError::Config(message)) => assert!(message.contains("must differ"), "{:?}: {}", kind, message),
            other => panic!("{:?}: bound anyway: {:?}", kind, other.map_err(|e| e.to_string())),
        }

        // None asked for, none there; one asked for, on the server's address.
        assert_eq!(bind(Config { server_port: 0, ..Config::default() }).await.unwrap(), None, "{:?}", kind);
        let addr = bind(Config { server_port: 0, metrics_port: Some(0), ..Config::default() }).await.unwrap().unwrap();
        assert!(addr.ip().is_loopback() && addr.port() != 0, "{:?}: {}", kind, addr);
    }
}

#[tokio::test]
async fn an_embedded_database_counts_too() {
    for format in [1, 2] {
        let dir = TempDir::new().unwrap();
        let options = diskdb::storage::rocksdb_storage::StorageOptions { new_database_format: format, ..Default::default() };
        let db = diskdb::Database::open_with_options(dir.path().join("db"), &options).unwrap();
        db.set("k", "v").await.unwrap();
        db.set("k2", "v").await.unwrap();
        assert_eq!(db.get("k").await.unwrap().as_deref(), Some("v"));
        let executor = db.executor();
        let metrics = executor.metrics();
        assert_eq!(metrics.command_stats("set").map(|(calls, _, errors)| (calls, errors)), Some((2, 0)), "format {}", format);
        assert_eq!(metrics.command_stats("get").map(|(calls, _, _)| calls), Some(1), "format {}", format);
        assert_eq!(metrics.command_stats("no-such-command"), None);
        assert_eq!(metrics.total_commands_processed(), 3, "format {}", format);
        assert_eq!((metrics.connected_clients(), metrics.total_connections_received()), (0, 0));

        metrics.set_slowlog_threshold(Duration::from_micros(1));
        db.set("slow", "v").await.unwrap();
        let entries = metrics.slowlog_entries(None);
        assert_eq!(entries.len(), 1, "format {}", format);
        assert_eq!(entries[0].args, ["SET", "slow", "v"], "format {}", format);

        // No server: the sections are there, with nothing to say of one.
        let text = match db.execute(Request::Info).await.unwrap() {
            diskdb::protocol::Response::String(Some(text)) => text,
            other => panic!("{:?}", other),
        };
        let all = sections(&text);
        assert_eq!(all["Server"]["tcp_port"], "0", "format {}", format);
        assert_eq!(number(&all["Server"], "storage_format"), u64::from(format));
        assert_eq!(all["Clients"]["connected_clients"], "0", "format {}", format);
        assert_eq!(db.execute(Request::DbSize).await.unwrap(), diskdb::protocol::Response::Integer(3), "format {}", format);
        assert_eq!(db.execute_str("DBSIZE").await.unwrap(), diskdb::protocol::Response::Integer(3), "format {}", format);
    }
}

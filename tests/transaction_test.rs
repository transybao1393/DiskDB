//! Transactions: `MULTI`, `EXEC`, `DISCARD`, `WATCH` and `UNWATCH`.
//!
//! - what a client sees over a connection, on both servers
//!   ([`wire`](self) tests at the top);
//! - `WATCH` against other clients, `DEL`, failed writes, the sweeper and a
//!   key that expires, with a clock the test moves;
//! - a differential test: seeded random transactions run once through
//!   `EXEC` on one database and once as plain commands on another; every
//!   reply and the final contents must be the same
//!   ([`a_transaction_replies_and_writes_what_its_commands_would_alone`]);
//! - isolation: clients move amounts between keys in transactions while
//!   readers check that the total never changes;
//! - atomicity across a crash, with the real binary and `kill -9`.
//!
//! Nothing here depends on how fast anything is: where a test waits, it
//! polls with a long deadline.

mod common;

use common::wire::{self, bulk, ok, Client, Value, KINDS};
use diskdb::clock::ManualClock;
use diskdb::commands::{CommandExecutor, TransactionOutcome, Watch};
use diskdb::protocol::{Request, Response};
use diskdb::storage::format::FormatMarker;
use diskdb::storage::migrate::check_database;
use diskdb::storage::rocksdb_storage::{database_options, RocksDBStorage, StorageOptions};
use diskdb::storage::Storage;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Upper bound for what should happen promptly; only reached when
/// something is broken.
const DEADLINE: Duration = Duration::from_secs(120);
const T0: u64 = 1_700_000_000_000;
const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";
const EXECABORT: &str = "EXECABORT Transaction discarded because of previous errors.";

fn simple(text: &str) -> Value {
    Value::Simple(text.to_string())
}

fn queued() -> Value {
    simple("QUEUED")
}

fn error(text: &str) -> Value {
    Value::Error(text.to_string())
}

/// Poll until `condition` holds.
async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let started = Instant::now();
    while !condition() {
        assert!(started.elapsed() < DEADLINE, "{} did not happen within {:?}", what, DEADLINE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ---------------------------------------------------------------------------
// Over a connection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn exec_answers_with_the_reply_of_each_command_in_its_own_shape() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut client = server.connect().await;
        assert_eq!(client.call(&["RPUSH", "list", "a", "b"]).await, Value::Int(2));

        assert_eq!(client.call(&["MULTI"]).await, ok());
        for command in [
            vec!["SET", "s", "1"],
            vec!["INCR", "s"],
            vec!["GET", "s"],
            vec!["PING"],
            vec!["TYPE", "list"],
            vec!["LPOP", "missing", "2"],
            vec!["LPOP", "missing"],
            vec!["LRANGE", "list", "0", "-1"],
            vec!["HSET", "h", "f", "v"],
            vec!["HGETALL", "h"],
            vec!["XADD", "x", "5-1", "f", "v"],
            vec!["XRANGE", "x", "-", "+"],
            vec!["DBSIZE"],
            vec!["ECHO", "hello"],
            vec!["UNWATCH"],
        ] {
            assert_eq!(client.call(&command).await, queued(), "{:?} {:?}", kind, command);
        }
        // Nothing has run yet.
        let mut other = server.connect().await;
        assert_eq!(other.call(&["EXISTS", "s", "h", "x"]).await, Value::Int(0));

        let entry = Value::Array(vec![bulk("5-1"), Value::Array(vec![bulk("f"), bulk("v")])]);
        assert_eq!(
            client.call(&["EXEC"]).await,
            Value::Array(vec![
                ok(),
                Value::Int(2),
                bulk("2"),
                simple("PONG"),
                simple("list"),
                Value::NilArray,
                Value::Nil,
                Value::Array(vec![bulk("a"), bulk("b")]),
                Value::Int(1),
                Value::Array(vec![bulk("f"), bulk("v")]),
                bulk("5-1"),
                Value::Array(vec![entry]),
                Value::Int(4),
                bulk("hello"),
                ok(),
            ]),
            "{:?}",
            kind
        );
        assert_eq!(other.call(&["GET", "s"]).await, bulk("2"));
        // The transaction is over: commands run at once again.
        assert_eq!(client.call(&["GET", "s"]).await, bulk("2"));
        // An empty transaction is an empty array.
        assert_eq!(client.call(&["MULTI"]).await, ok());
        assert_eq!(client.call(&["EXEC"]).await, Value::Array(vec![]));
        server.shut_down().await;
    }
}

#[tokio::test]
async fn an_error_while_a_command_runs_is_that_commands_alone() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut client = server.connect().await;
        assert_eq!(client.call(&["SET", "text", "abc"]).await, ok());
        assert_eq!(client.call(&["MULTI"]).await, ok());
        for command in [
            vec!["SET", "a", "1"],
            vec!["LPUSH", "text", "x"],
            vec!["INCR", "text"],
            vec!["SET", "b", "2"],
            vec!["DECRBY", "text", "1"],
            vec!["XADD", "stream", "0-0", "f", "v"],
        ] {
            assert_eq!(client.call(&command).await, queued());
        }
        let replies = client.call(&["EXEC"]).await;
        let items = replies.items();
        assert_eq!(items[0], ok());
        assert_eq!(items[1], error(WRONGTYPE));
        assert!(matches!(&items[2], Value::Error(text) if text.contains("not an integer")), "{:?}", items[2]);
        assert_eq!(items[3], ok());
        assert!(matches!(&items[4], Value::Error(text) if text.contains("not an integer")), "{:?}", items[4]);
        assert!(matches!(&items[5], Value::Error(_)), "{:?}", items[5]);
        assert_eq!(
            client.call(&["MGET", "a", "b", "text"]).await,
            Value::Array(vec![bulk("1"), bulk("2"), bulk("abc")]),
            "{:?}",
            kind
        );
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_command_that_cannot_be_queued_makes_exec_run_nothing() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut client = server.connect().await;
        let spoilers: [(&[&str], &str); 7] = [
            (&["NOSUCH", "x"], "ERR unknown command 'NOSUCH'"),
            (&["GETDEL"], "ERR wrong number of arguments for 'getdel' command"),
            (&["SET", "k", "v", "EX", "soon"], "ERR value is not an integer or out of range"),
            (&["BACKUP"], "ERR Command not allowed inside a transaction"),
            (&["BACKUP", "name"], "ERR Command not allowed inside a transaction"),
            (&["AUTH", "password"], "ERR Command not allowed inside a transaction"),
            (&["HELLO", "2"], "ERR Command not allowed inside a transaction"),
        ];
        for (spoiler, message) in spoilers {
            assert_eq!(client.call(&["MULTI"]).await, ok());
            assert_eq!(client.call(&["SET", "before", "1"]).await, queued());
            let reply = client.call(spoiler).await;
            assert_eq!(reply, error(message), "{:?} {:?}", kind, spoiler);
            // Commands after the error are still answered as queued.
            assert_eq!(client.call(&["SET", "after", "1"]).await, queued());
            assert_eq!(client.call(&["EXEC"]).await, error(EXECABORT), "{:?} {:?}", kind, spoiler);
            assert_eq!(client.call(&["EXISTS", "before", "after"]).await, Value::Int(0));
            // The connection is out of the transaction.
            assert_eq!(client.call(&["EXEC"]).await, error("ERR EXEC without MULTI"));
        }
        let stats = server.executor.metrics().transaction_stats();
        assert_eq!((stats.discarded_by_errors, stats.executed), (7, 0));
        server.shut_down().await;
    }
}

#[tokio::test]
async fn multi_exec_discard_and_watch_in_the_wrong_place() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut client = server.connect().await;
        assert_eq!(client.call(&["EXEC"]).await, error("ERR EXEC without MULTI"));
        assert_eq!(client.call(&["DISCARD"]).await, error("ERR DISCARD without MULTI"));
        assert_eq!(client.call(&["MULTI", "x"]).await, error("ERR wrong number of arguments for 'multi' command"));
        assert_eq!(client.call(&["EXEC", "x"]).await, error("ERR wrong number of arguments for 'exec' command"));
        assert_eq!(client.call(&["WATCH"]).await, error("ERR wrong number of arguments for 'watch' command"));
        assert_eq!(client.call(&["UNWATCH"]).await, ok());

        assert_eq!(client.call(&["MULTI"]).await, ok());
        assert_eq!(client.call(&["SET", "k", "1"]).await, queued());
        // Neither of these spoils the transaction.
        assert_eq!(client.call(&["MULTI"]).await, error("ERR MULTI calls can not be nested"));
        assert_eq!(client.call(&["WATCH", "k"]).await, error("ERR WATCH inside MULTI is not allowed"));
        assert_eq!(client.call(&["EXEC"]).await, Value::Array(vec![ok()]), "{:?}", kind);
        assert_eq!(client.call(&["GET", "k"]).await, bulk("1"));

        // DISCARD drops the queue.
        assert_eq!(client.call(&["MULTI"]).await, ok());
        assert_eq!(client.call(&["SET", "k", "2"]).await, queued());
        assert_eq!(client.call(&["DISCARD"]).await, ok());
        assert_eq!(client.call(&["GET", "k"]).await, bulk("1"));
        assert_eq!(client.call(&["DISCARD"]).await, error("ERR DISCARD without MULTI"));
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_transaction_works_in_the_line_protocol() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut client = server.connect().await;
        assert_eq!(client.line("MULTI").await, "OK");
        assert_eq!(client.line("SET greeting hello").await, "QUEUED");
        assert_eq!(client.line("INCR n").await, "QUEUED");
        // The words are the parser's, and the C parser has its own.
        let refused = client.line("NOPE").await;
        assert!(refused.starts_with("ERROR: ") && refused.to_lowercase().contains("command"), "{:?}: {}", kind, refused);
        assert_eq!(client.line("EXEC").await, format!("ERROR: {}", EXECABORT));
        assert_eq!(client.line("GET greeting").await, "(nil)");

        assert_eq!(client.line("MULTI").await, "OK");
        assert_eq!(client.line("SET greeting hello").await, "QUEUED");
        assert_eq!(client.line("INCR n").await, "QUEUED");
        assert_eq!(client.line("GET greeting").await, "QUEUED");
        // One line per reply, as an array is printed.
        assert_eq!(client.lines("EXEC", 3).await, ["OK", "1", "hello"], "{:?}", kind);
        assert_eq!(client.line("MULTI").await, "OK");
        assert_eq!(client.line("EXEC").await, "(empty array)");
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_database_in_format_1_refuses_multi_and_watch() {
    for kind in KINDS {
        let server = wire::start(kind, 1).await;
        let mut client = server.connect().await;
        for command in [&["MULTI"][..], &["WATCH", "k"][..]] {
            let reply = client.call(command).await;
            let text = reply.error();
            assert!(text.contains("storage format 1") && text.contains("diskdb migrate --to 2"), "{:?}: {}", kind, text);
        }
        // The connection is not in a transaction: commands run.
        assert_eq!(client.call(&["SET", "k", "v"]).await, ok());
        assert_eq!(client.call(&["GET", "k"]).await, bulk("v"));
        assert_eq!(client.call(&["EXEC"]).await, error("ERR EXEC without MULTI"));
        assert_eq!(client.call(&["UNWATCH"]).await, ok());
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_pipelined_transaction_is_answered_in_order() {
    // What `redis-py`'s `pipeline(transaction=True)` sends: everything in
    // one write, read afterwards.
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut client = server.connect().await;
        let mut pipeline = Vec::new();
        pipeline.extend(wire::resp(&["MULTI"]));
        for i in 0..200 {
            pipeline.extend(wire::resp(&["RPUSH", "list", &i.to_string()]));
        }
        pipeline.extend(wire::resp(&["LLEN", "list"]));
        pipeline.extend(wire::resp(&["EXEC"]));
        pipeline.extend(wire::resp(&["LLEN", "list"]));
        client.send(&pipeline).await;
        assert_eq!(client.read().await, Some(ok()));
        for _ in 0..201 {
            assert_eq!(client.read().await, Some(queued()));
        }
        let replies = client.read().await.unwrap();
        assert_eq!(replies.items().len(), 201, "{:?}", kind);
        assert_eq!(replies.items()[199], Value::Int(200));
        assert_eq!(replies.items()[200], Value::Int(200));
        assert_eq!(client.read().await, Some(Value::Int(200)));
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_connection_that_closes_inside_multi_runs_nothing_and_leaves_no_watch() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut clients = Vec::new();
        for i in 0..5 {
            let mut client = server.connect().await;
            assert_eq!(client.call(&["WATCH", "shared", &format!("own{}", i)]).await, ok());
            assert_eq!(client.call(&["MULTI"]).await, ok());
            assert_eq!(client.call(&["SET", "shared", "written"]).await, queued());
            clients.push(client);
        }
        assert_eq!(server.executor.watched_keys(), 6, "{:?}", kind);
        assert_eq!(server.executor.metrics().transaction_stats().watching_clients, 5);
        // One leaves with QUIT, the others just close.
        let mut quitter = clients.pop().unwrap();
        assert_eq!(quitter.call(&["QUIT"]).await, ok());
        assert_eq!(quitter.read().await, None);
        drop(clients);
        let executor = server.executor.clone();
        eventually("forgetting the watches of closed connections", || executor.watched_keys() == 0).await;
        eventually("counting the dropped transactions", || executor.metrics().transaction_stats().discarded == 5).await;
        assert_eq!(server.executor.metrics().transaction_stats().watching_clients, 0);
        let mut client = server.connect().await;
        assert_eq!(client.call(&["EXISTS", "shared"]).await, Value::Int(0), "{:?}", kind);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn the_queue_of_a_connection_is_bounded() {
    for kind in KINDS {
        let server = wire::start_with(kind, 2, None, |config| config.max_transaction_commands = 10).await;
        let mut client = server.connect().await;
        assert_eq!(client.call(&["MULTI"]).await, ok());
        for _ in 0..10 {
            assert_eq!(client.call(&["INCR", "n"]).await, queued());
        }
        let refused = client.call(&["INCR", "n"]).await;
        assert!(refused.error().contains("DISKDB_MAX_TRANSACTION_COMMANDS"), "{:?}: {:?}", kind, refused);
        assert_eq!(client.call(&["EXEC"]).await, error(EXECABORT));
        assert_eq!(client.call(&["GET", "n"]).await, Value::Nil);
        // Ten commands are allowed.
        assert_eq!(client.call(&["MULTI"]).await, ok());
        for _ in 0..10 {
            assert_eq!(client.call(&["INCR", "n"]).await, queued());
        }
        assert_eq!(client.call(&["EXEC"]).await.items().len(), 10);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn watch_makes_exec_run_nothing_after_a_write_to_a_watched_key() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut client = server.connect().await;
        let mut other = server.connect().await;
        assert_eq!(other.call(&["SET", "balance", "10"]).await, ok());
        assert_eq!(other.call(&["RPUSH", "queue", "a"]).await, Value::Int(1));

        // Each of these, done by another client between WATCH and EXEC,
        // makes EXEC answer the null array.
        let writes: [&[&str]; 7] = [
            &["SET", "balance", "11"],
            &["INCR", "balance"],
            &["DEL", "balance"],
            &["DEL", "other", "balance"],
            &["EXPIRE", "balance", "100"],
            &["MSET", "x", "1", "balance", "5"],
            // A write that changes nothing still counts: watches are
            // marked by the keys a command names.
            &["DEL", "balance", "balance"],
        ];
        for write in writes {
            assert_eq!(other.call(&["SET", "balance", "10"]).await, ok());
            assert_eq!(other.call(&["DEL", "result"]).await.int() >= 0, true);
            assert_eq!(client.call(&["WATCH", "balance", "unrelated"]).await, ok());
            assert_eq!(client.call(&["GET", "balance"]).await, bulk("10"));
            assert!(!matches!(other.call(write).await, Value::Error(_)));
            assert_eq!(client.call(&["MULTI"]).await, ok());
            assert_eq!(client.call(&["SET", "result", "done"]).await, queued());
            assert_eq!(client.call(&["EXEC"]).await, Value::NilArray, "{:?} {:?}", kind, write);
            assert_eq!(client.call(&["EXISTS", "result"]).await, Value::Int(0));
        }
        // A write by the watching connection itself counts as well.
        assert_eq!(client.call(&["WATCH", "balance"]).await, ok());
        assert_eq!(client.call(&["SET", "balance", "12"]).await, ok());
        assert_eq!(client.call(&["MULTI"]).await, ok());
        assert_eq!(client.call(&["EXEC"]).await, Value::NilArray);

        // These do not: reads, writes to other keys, and a write that was
        // refused with an error.
        let harmless: [&[&str]; 5] = [
            &["GET", "balance"],
            &["SET", "elsewhere", "1"],
            &["LPUSH", "balance", "x"],
            &["INCR", "queue"],
            &["TTL", "balance"],
        ];
        assert_eq!(other.call(&["SET", "balance", "abc"]).await, ok());
        for harmless in harmless {
            assert_eq!(client.call(&["WATCH", "balance", "queue"]).await, ok());
            other.call(harmless).await;
            assert_eq!(client.call(&["MULTI"]).await, ok());
            assert_eq!(client.call(&["APPEND", "result", "x"]).await, queued());
            assert_eq!(client.call(&["EXEC"]).await.items().len(), 1, "{:?} {:?}", kind, harmless);
        }
        assert_eq!(client.call(&["GET", "result"]).await, bulk("xxxxx"));
        assert_eq!(server.executor.watched_keys(), 0);
        let stats = server.executor.metrics().transaction_stats();
        assert_eq!((stats.aborted_by_watch, stats.executed), (8, 5), "{:?}", kind);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn exec_discard_and_unwatch_forget_the_watched_keys() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut client = server.connect().await;
        let mut other = server.connect().await;

        // After an EXEC that ran nothing, the next transaction runs.
        assert_eq!(client.call(&["WATCH", "k"]).await, ok());
        assert_eq!(other.call(&["SET", "k", "1"]).await, ok());
        assert_eq!(client.call(&["MULTI"]).await, ok());
        assert_eq!(client.call(&["EXEC"]).await, Value::NilArray);
        assert_eq!(server.executor.watched_keys(), 0);
        assert_eq!(client.call(&["MULTI"]).await, ok());
        assert_eq!(client.call(&["EXEC"]).await, Value::Array(vec![]));

        // UNWATCH.
        assert_eq!(client.call(&["WATCH", "k", "l"]).await, ok());
        assert_eq!(client.call(&["WATCH", "k", "m"]).await, ok());
        assert_eq!(server.executor.watched_keys(), 3);
        assert_eq!(other.call(&["SET", "k", "2"]).await, ok());
        assert_eq!(client.call(&["UNWATCH"]).await, ok());
        assert_eq!(server.executor.watched_keys(), 0);
        assert_eq!(client.call(&["MULTI"]).await, ok());
        assert_eq!(client.call(&["EXEC"]).await, Value::Array(vec![]), "{:?}", kind);

        // DISCARD.
        assert_eq!(client.call(&["WATCH", "k"]).await, ok());
        assert_eq!(other.call(&["SET", "k", "3"]).await, ok());
        assert_eq!(client.call(&["MULTI"]).await, ok());
        assert_eq!(client.call(&["DISCARD"]).await, ok());
        assert_eq!(server.executor.watched_keys(), 0);
        assert_eq!(client.call(&["MULTI"]).await, ok());
        assert_eq!(client.call(&["EXEC"]).await, Value::Array(vec![]), "{:?}", kind);

        // An EXEC answered EXECABORT.
        assert_eq!(client.call(&["WATCH", "k"]).await, ok());
        assert_eq!(client.call(&["MULTI"]).await, ok());
        assert!(matches!(client.call(&["NOSUCH"]).await, Value::Error(_)));
        assert_eq!(client.call(&["EXEC"]).await, error(EXECABORT));
        assert_eq!(server.executor.watched_keys(), 0);

        // A transaction of another client that writes the key marks it.
        assert_eq!(client.call(&["WATCH", "k"]).await, ok());
        assert_eq!(other.call(&["MULTI"]).await, ok());
        assert_eq!(other.call(&["APPEND", "k", "x"]).await, queued());
        assert_eq!(other.call(&["EXEC"]).await, Value::Array(vec![Value::Int(2)]));
        assert_eq!(client.call(&["MULTI"]).await, ok());
        assert_eq!(client.call(&["EXEC"]).await, Value::NilArray, "{:?}", kind);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn transactions_are_counted_and_a_slow_exec_is_logged() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut client = server.connect().await;
        // Everything is slow. Set once the server has answered: it applies
        // its own setting when it starts to serve.
        server.executor.metrics().set_slowlog_threshold(Duration::from_micros(1));
        assert_eq!(client.call(&["WATCH", "w"]).await, ok());
        assert_eq!(client.call(&["MULTI"]).await, ok());
        for i in 0..300 {
            assert_eq!(client.call(&["RPUSH", "list", &i.to_string()]).await, queued());
        }
        assert_eq!(client.call(&["LPUSH", "list"]).await.error().is_empty(), false);
        assert_eq!(client.call(&["DISCARD"]).await, ok());
        assert_eq!(client.call(&["MULTI"]).await, ok());
        for i in 0..300 {
            assert_eq!(client.call(&["RPUSH", "list", &i.to_string()]).await, queued());
        }
        assert_eq!(client.call(&["INCR", "list"]).await, queued());
        assert_eq!(client.call(&["EXEC"]).await.items().len(), 301);

        let info = client.call(&["INFO", "transactions"]).await.text();
        for line in [
            "# Transactions",
            "transactions_executed:1",
            "transaction_commands_executed:301",
            "transactions_aborted_by_watch:0",
            "transactions_discarded_by_errors:0",
            "transactions_discarded:1",
            "transactions_failed:0",
            "watched_keys:0",
            "watching_clients:0",
        ] {
            assert!(info.lines().any(|found| found == line), "{:?}: no {:?} in {:?}", kind, line, info);
        }
        let metrics = server.executor.metrics();
        assert_eq!(metrics.command_stats("multi").map(|stats| stats.0), Some(2));
        assert_eq!(metrics.command_stats("exec").map(|stats| (stats.0, stats.2)), Some((1, 0)));
        assert_eq!(metrics.command_stats("discard").map(|stats| stats.0), Some(1));
        assert_eq!(metrics.command_stats("watch").map(|stats| stats.0), Some(1));
        // The commands of the transaction are counted as themselves, the
        // failed one as failed.
        assert_eq!(metrics.command_stats("rpush").map(|stats| stats.0), Some(300));
        assert_eq!(metrics.command_stats("incr").map(|stats| (stats.0, stats.2)), Some((1, 1)));
        let slow = metrics.slowlog_entries(None);
        assert!(slow.iter().any(|entry| entry.args == ["EXEC"]), "{:?}: no EXEC in {:?}", kind, slow);
        let all = client.call(&["INFO"]).await.text();
        assert!(all.contains("cmdstat_exec:calls=1,"), "{}", all);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// With a clock of the test's own
// ---------------------------------------------------------------------------

/// A format-2 database with a clock the test moves.
struct Db {
    dir: Arc<TempDir>,
    clock: Arc<ManualClock>,
    storage: Arc<RocksDBStorage>,
    executor: Arc<CommandExecutor>,
}

impl Db {
    fn with(options: StorageOptions, clock: Arc<ManualClock>) -> Db {
        let dir = Arc::new(TempDir::new().unwrap());
        Db::open(dir, options, clock)
    }

    fn open(dir: Arc<TempDir>, options: StorageOptions, clock: Arc<ManualClock>) -> Db {
        let storage = Arc::new(RocksDBStorage::with_options(dir.path().join("db"), &options).unwrap());
        let executor = Arc::new(CommandExecutor::with_clock(storage.clone(), clock.clone()));
        Db { dir, clock, storage, executor }
    }

    /// A database in which a collection of more than four entries is
    /// stored per element.
    fn small() -> Db {
        Db::with(small_options(), Arc::new(ManualClock::new(T0)))
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("db")
    }

    /// Close the database: where it is, and its directory, which is
    /// removed when the returned handle is dropped.
    fn close(self) -> (PathBuf, Arc<TempDir>) {
        (self.path(), self.dir.clone())
    }

    async fn run<S: AsRef<str>>(&self, args: &[S]) -> Response {
        match request(args) {
            Ok(request) => match self.executor.execute(request).await {
                Ok(reply) => reply,
                Err(error) => Response::Error(error.to_string()),
            },
            Err(reply) => reply,
        }
    }

    async fn watch(&self, keys: &[&str]) -> Option<Watch> {
        let mut watch = None;
        let keys: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
        self.executor.watch(&mut watch, &keys).unwrap();
        watch
    }

    /// `MULTI`, the commands, `EXEC`.
    async fn exec(&self, commands: &[&[&str]], watch: Option<Watch>) -> TransactionOutcome {
        let requests = commands.iter().map(|args| request(args).unwrap()).collect();
        self.executor.transaction(requests, watch).await.unwrap()
    }

    fn check(&self, context: &str) {
        let report = self.storage.check().unwrap().expect("a format-2 database has a checker");
        assert!(report.problems.is_empty(), "{}: {:?}", context, report.problems);
    }
}

fn small_options() -> StorageOptions {
    StorageOptions { inline_max_entries: 4, inline_max_bytes: 96, ..StorageOptions::default() }
}

/// A request as a RESP client would send it, or the error reply to it.
fn request<S: AsRef<str>>(args: &[S]) -> std::result::Result<Request, Response> {
    let args: Vec<Vec<u8>> = args.iter().map(|arg| arg.as_ref().as_bytes().to_vec()).collect();
    Request::from_resp_args(args).map_err(|error| Response::Error(error.to_string()))
}

fn text(value: &str) -> Response {
    Response::String(Some(value.to_string()))
}

#[tokio::test]
async fn a_watched_key_that_expires_or_is_swept_makes_exec_run_nothing() {
    let db = Db::small();
    let set: &[&[&str]] = &[&["SET", "result", "done"]];

    // The key expires between WATCH and EXEC; its record is still there.
    assert_eq!(db.run(&["SET", "k", "v", "PX", "1000"]).await, Response::Ok);
    let watch = db.watch(&["k"]).await;
    db.clock.advance(999);
    assert!(matches!(db.exec(&[&["GET", "k"]], watch).await, TransactionOutcome::Executed(_)));
    let watch = db.watch(&["k"]).await;
    db.clock.advance(1);
    assert_eq!(db.exec(set, watch).await, TransactionOutcome::Aborted);
    assert_eq!(db.run(&["EXISTS", "result"]).await, Response::Integer(0));

    // A key that had expired already when it was watched has not changed
    // by being expired still.
    let watch = db.watch(&["k"]).await;
    db.clock.advance(5000);
    assert!(matches!(db.exec(&[&["GET", "k"]], watch).await, TransactionOutcome::Executed(_)));

    // The sweeper removes a watched key: a per-element collection here.
    let members: Vec<String> = (0..9).map(|i| i.to_string()).collect();
    let mut sadd = vec!["SADD".to_string(), "set".to_string()];
    sadd.extend(members);
    assert_eq!(db.run(&sadd).await, Response::Integer(9));
    assert_eq!(db.run(&["PEXPIRE", "set", "50"]).await, Response::Integer(1));
    // Watched while it is live, and expired when the sweeper comes by.
    let watch = db.watch(&["set"]).await;
    db.clock.advance(50);
    let report = db.executor.sweep_expired(1000).await.unwrap();
    assert_eq!(report.removed, 2, "{:?}", report);
    assert!(watch.as_ref().is_some_and(|watch| watch.is_dirty()));
    assert_eq!(db.exec(set, watch).await, TransactionOutcome::Aborted);

    // Without an expiry in between, the same transaction runs.
    assert_eq!(db.run(&["SET", "k", "v", "PX", "1000"]).await, Response::Ok);
    let watch = db.watch(&["k", "set"]).await;
    assert_eq!(db.exec(set, watch).await, TransactionOutcome::Executed(vec![Response::Ok]));
    assert_eq!(db.executor.watched_keys(), 0);
    db.check("after the watches");
}

#[tokio::test]
async fn a_reserved_key_is_refused_by_watch_and_leaves_nothing_watched() {
    let db = Db::small();
    let mut watch = None;
    let keys = vec!["fine".to_string(), "\0reserved".to_string()];
    assert!(db.executor.watch(&mut watch, &keys).is_err());
    assert_eq!(db.executor.watched_keys(), 0);
    assert!(watch.is_none());
}

#[tokio::test]
async fn a_transaction_command_from_an_embedded_caller_is_refused() {
    let db = Db::small();
    for command in [&["MULTI"][..], &["EXEC"][..], &["DISCARD"][..], &["WATCH", "k"][..], &["UNWATCH"][..]] {
        let reply = db.run(command).await;
        assert!(matches!(&reply, Response::Error(text) if text.contains("CommandExecutor::transaction")), "{:?}", reply);
    }
    // And inside a transaction they are that command's error.
    let outcome = db.exec(&[&["SET", "a", "1"], &["MULTI"], &["WATCH", "a"], &["BACKUP"], &["GET", "a"]], None).await;
    let TransactionOutcome::Executed(replies) = outcome else { panic!("the transaction did not run") };
    assert_eq!(replies[0], Response::Ok);
    for reply in &replies[1..4] {
        assert_eq!(reply, &Response::Error("ERR Command not allowed inside a transaction".to_string()));
    }
    assert_eq!(replies[4], text("1"));
}

#[tokio::test]
async fn a_transaction_that_cannot_go_on_writes_nothing() {
    // A record that cannot be decoded lies at `broken`: a command that
    // reads it fails with an error that is not the command's own.
    let dir = Arc::new(TempDir::new().unwrap());
    let clock = Arc::new(ManualClock::new(T0));
    let db = Db::open(dir.clone(), small_options(), clock.clone());
    assert_eq!(db.run(&["SET", "kept", "old"]).await, Response::Ok);
    let path = db.path();
    drop(db);
    {
        let raw = rocksdb::DB::open(&database_options(&small_options()), &path).unwrap();
        raw.put(b"broken", [0xff, 0xff, 0xff]).unwrap();
    }
    let db = Db::open(dir, small_options(), clock);
    let mut rpush = vec!["RPUSH", "list"];
    rpush.extend(["a", "b", "c", "d", "e", "f"]);
    let requests: Vec<Request> = [&["SET", "kept", "new"][..], &rpush[..], &["GET", "broken"][..], &["SET", "late", "1"][..]]
        .iter()
        .map(|args| request(args).unwrap())
        .collect();
    let watch = db.watch(&["kept"]).await;
    let failed = db.executor.transaction(requests, watch).await;
    assert!(failed.is_err(), "{:?}", failed);
    assert_eq!(db.run(&["GET", "kept"]).await, text("old"));
    assert_eq!(db.run(&["EXISTS", "list", "late"]).await, Response::Integer(0));
    assert_eq!(db.executor.watched_keys(), 0);
    let stats = db.executor.metrics().transaction_stats();
    assert_eq!((stats.failed, stats.executed), (1, 0));
    assert_eq!(db.executor.metrics().command_stats("exec").map(|stats| (stats.0, stats.2)), Some((1, 1)));
    // The database goes on working.
    assert_eq!(db.exec(&[&["SET", "kept", "new"]], None).await, TransactionOutcome::Executed(vec![Response::Ok]));
    assert_eq!(db.run(&["GET", "kept"]).await, text("new"));
}

#[tokio::test]
async fn every_command_of_a_transaction_sees_the_same_time_and_the_marker_is_written_once() {
    let db = Db::small();
    assert_ne!(db.storage.format(), FormatMarker::FORMAT2_WITH_EXPIRY);
    let outcome = db
        .exec(&[&["SET", "k", "v", "PX", "100"], &["PTTL", "k"], &["XADD", "x", "*", "f", "v"], &["XADD", "x", "*", "f", "v"]], None)
        .await;
    assert_eq!(
        outcome,
        TransactionOutcome::Executed(vec![
            Response::Ok,
            Response::Integer(100),
            text(&format!("{}-0", T0)),
            text(&format!("{}-1", T0)),
        ])
    );
    // The first expiry time of the database was stored by a transaction.
    assert_eq!(db.storage.format(), FormatMarker::FORMAT2_WITH_EXPIRY);
    let (path, _dir) = db.close();
    let outcome = check_database(&path).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.problems);
    assert_eq!(outcome.marker, Some(FormatMarker::FORMAT2_WITH_EXPIRY));
}

// ---------------------------------------------------------------------------
// The differential test
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
}

const KEYS: [&str; 8] = ["k0", "k1", "k2", "k3", "k4", "k5", "k6", "k7"];
const VALUES: [&str; 8] = ["", "v", "12", "-3", "a longer value with spaces", "9223372036854775807", "x\r\ny", "é"];
const JSON: [&str; 4] = ["{\"a\":1}", "[1,2,3]", "\"text\"", "not json"];

fn key(rng: &mut Rng) -> String {
    rng.pick(&KEYS).to_string()
}

fn member(rng: &mut Rng) -> String {
    format!("m{}", rng.below(24))
}

fn value(rng: &mut Rng) -> String {
    rng.pick(&VALUES).to_string()
}

fn several(rng: &mut Rng, mut item: impl FnMut(&mut Rng) -> Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for _ in 0..1 + rng.below(7) {
        out.extend(item(rng));
    }
    out
}

fn words(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| part.to_string()).collect()
}

/// One random command. Keys and members come from small sets, so that
/// commands meet each other's values, values of the wrong type, and
/// collections on both sides of the inline thresholds.
fn random_command(rng: &mut Rng) -> Vec<String> {
    let arm = rng.below(84);
    // Three times in four a command goes to a key that commands of its
    // type prefer, so that collections live long enough to grow; the
    // fourth time to any key, which is how values of the wrong type and
    // replaced values are met.
    let preferred: &[&str] = match arm {
        0..=15 | 66 => &["k0", "k1"],
        16..=23 | 62 | 67..=69 => &["k2"],
        24..=32 | 63 => &["k3"],
        33..=42 | 64 | 70..=72 => &["k4"],
        43..=51 | 65 | 73..=80 => &["k5"],
        52..=54 | 81 => &["k6"],
        55 | 56 => &["k7"],
        _ => &KEYS,
    };
    let k = if rng.below(4) < 3 { rng.pick(preferred).to_string() } else { key(rng) };
    let everything = || (0..24).map(|i| format!("m{}", i));
    let mut command = match arm {
        // Whole collections emptied at once.
        62 => vec!["LPOP".to_string(), k, "500".to_string()],
        63 => vec!["SREM".to_string(), k].into_iter().chain(everything()).collect(),
        64 => vec!["HDEL".to_string(), k].into_iter().chain(everything()).collect(),
        65 => vec!["ZREM".to_string(), k].into_iter().chain(everything()).collect(),
        0..=2 => vec!["SET".to_string(), k, value(rng)],
        3 => {
            let mut command = vec!["SET".to_string(), k, value(rng)];
            match rng.below(6) {
                0 => command.extend(words(&["EX", "2"])),
                1 => command.extend(vec!["PX".to_string(), (1 + rng.below(3000)).to_string()]),
                2 => command.extend(words(&["KEEPTTL"])),
                3 => command.extend(words(&["NX", "GET"])),
                4 => command.extend(words(&["XX", "PX", "700"])),
                _ => command.extend(vec!["PXAT".to_string(), (T0 + rng.below(20_000)).to_string()]),
            }
            command
        }
        4 => vec!["GET".to_string(), k],
        5 => vec!["APPEND".to_string(), k, value(rng)],
        6 => vec!["INCR".to_string(), k],
        7 => vec!["INCRBY".to_string(), k, (rng.below(2000) as i64 - 1000).to_string()],
        8 => vec!["DECR".to_string(), k],
        9 => vec!["STRLEN".to_string(), k],
        10 => vec!["MSET".to_string(), k, value(rng), key(rng), value(rng)],
        11 => vec!["MGET".to_string(), k, key(rng), key(rng)],
        12 => vec!["SETNX".to_string(), k, value(rng)],
        13 => vec!["PSETEX".to_string(), k, (1 + rng.below(3000)).to_string(), value(rng)],
        14 => {
            let mut command = vec!["GETEX".to_string(), k];
            match rng.below(3) {
                0 => {}
                1 => command.push("PERSIST".to_string()),
                _ => command.extend(vec!["PX".to_string(), (1 + rng.below(3000)).to_string()]),
            }
            command
        }
        15 => vec!["GETDEL".to_string(), k],

        16..=18 => {
            let mut command = vec![if rng.below(2) == 0 { "RPUSH" } else { "LPUSH" }.to_string(), k];
            command.extend(several(rng, |rng| vec![value(rng)]));
            command
        }
        19 | 20 => {
            let mut command = vec![if rng.below(2) == 0 { "LPOP" } else { "RPOP" }.to_string(), k];
            if rng.below(2) == 0 {
                command.push(rng.below(6).to_string());
            }
            command
        }
        21 => vec!["LRANGE".to_string(), k, (rng.below(8) as i64 - 4).to_string(), (rng.below(12) as i64 - 3).to_string()],
        22 => vec!["LRANGE".to_string(), k, "0".to_string(), "-1".to_string()],
        23 => vec!["LLEN".to_string(), k],

        24..=26 => {
            let mut command = vec!["SADD".to_string(), k];
            command.extend(several(rng, |rng| vec![member(rng)]));
            command
        }
        27 | 28 => {
            let mut command = vec!["SREM".to_string(), k];
            command.extend(several(rng, |rng| vec![member(rng)]));
            command
        }
        29 => vec!["SMEMBERS".to_string(), k],
        30 => vec!["SISMEMBER".to_string(), k, member(rng)],
        31 => vec!["SCARD".to_string(), k],
        32 => vec!["SSCAN".to_string(), k, "0".to_string(), "COUNT".to_string(), (1 + rng.below(9)).to_string()],

        33..=35 => {
            let mut command = vec!["HSET".to_string(), k];
            command.extend(several(rng, |rng| vec![member(rng), value(rng)]));
            command
        }
        36 | 37 => {
            let mut command = vec!["HDEL".to_string(), k];
            command.extend(several(rng, |rng| vec![member(rng)]));
            command
        }
        38 => vec!["HGETALL".to_string(), k],
        39 => vec!["HGET".to_string(), k, member(rng)],
        40 => vec!["HMGET".to_string(), k, member(rng), member(rng), member(rng)],
        41 => vec![rng.pick(&["HLEN", "HEXISTS"]).to_string(), k.clone()]
            .into_iter()
            .chain((rng.below(2) == 0).then(|| member(rng)))
            .collect(),
        42 => vec!["HSCAN".to_string(), k, "0".to_string(), "COUNT".to_string(), (1 + rng.below(9)).to_string()],

        43..=45 => {
            let mut command = vec!["ZADD".to_string(), k];
            command.extend(several(rng, |rng| vec![(rng.below(9) as i64 - 4).to_string(), member(rng)]));
            command
        }
        46 | 47 => {
            let mut command = vec!["ZREM".to_string(), k];
            command.extend(several(rng, |rng| vec![member(rng)]));
            command
        }
        48 => {
            let mut command =
                vec!["ZRANGE".to_string(), k, (rng.below(8) as i64 - 4).to_string(), (rng.below(12) as i64 - 3).to_string()];
            if rng.below(2) == 0 {
                command.push("WITHSCORES".to_string());
            }
            command
        }
        49 => words(&["ZRANGE", &k, "0", "-1", "WITHSCORES"]),
        50 => vec![rng.pick(&["ZSCORE", "ZCARD"]).to_string(), k, member(rng)],
        51 => vec!["ZSCAN".to_string(), k, "0".to_string(), "COUNT".to_string(), (1 + rng.below(9)).to_string()],

        52 | 53 => {
            let id = match rng.below(4) {
                0 => format!("{}-{}", rng.below(4), rng.below(4)),
                _ => "*".to_string(),
            };
            let mut command = vec!["XADD".to_string(), k, id];
            command.extend(several(rng, |rng| vec![member(rng), value(rng)]));
            command
        }
        54 => vec![rng.pick(&["XLEN", "XRANGE"]).to_string(), k, "-".to_string(), "+".to_string()],

        55 => vec!["JSON.SET".to_string(), k, "$".to_string(), rng.pick(&JSON).to_string()],
        56 => vec![rng.pick(&["JSON.GET", "JSON.DEL"]).to_string(), k, "$".to_string()],

        57 => {
            let mut command = vec!["DEL".to_string(), k];
            for _ in 0..rng.below(3) {
                command.push(key(rng));
            }
            command
        }
        58 => vec![rng.pick(&["EXISTS", "TYPE", "TTL", "PTTL", "PEXPIRETIME", "EXPIRETIME", "PERSIST"]).to_string(), k],
        59 | 60 => {
            let (name, time) = match rng.below(5) {
                0 => ("EXPIRE", rng.below(4).to_string()),
                1 => ("PEXPIREAT", (T0 + rng.below(30_000)).to_string()),
                2 => ("EXPIREAT", (T0 / 1000 + rng.below(30)).to_string()),
                3 => ("PEXPIRE", "-1".to_string()),
                _ => ("PEXPIRE", (1 + rng.below(4000)).to_string()),
            };
            let mut command = vec![name.to_string(), k, time];
            if rng.below(3) == 0 {
                command.push(rng.pick(&["NX", "XX", "GT", "LT"]).to_string());
            }
            command
        }
        // The commands added for Redis compatibility.
        66 => vec!["GETRANGE".to_string(), k, (rng.below(8) as i64 - 4).to_string(), (rng.below(12) as i64 - 3).to_string()],
        67 => vec!["LINDEX".to_string(), k, (rng.below(12) as i64 - 6).to_string()],
        68 | 69 => vec!["LTRIM".to_string(), k, (rng.below(6) as i64 - 2).to_string(), (rng.below(12) as i64 - 4).to_string()],
        70 | 71 => vec![
            "HINCRBY".to_string(),
            k,
            if rng.below(3) == 0 { member(rng) } else { format!("n{}", rng.below(3)) },
            rng.pick(&["1", "-7", "40", "9223372036854775807"]).to_string(),
        ],
        72 => vec![rng.pick(&["HKEYS", "HVALS"]).to_string(), k],
        73 | 74 => vec![
            "ZINCRBY".to_string(),
            k,
            rng.pick(&["1", "-2.5", "0", "inf", "-inf", "1e300"]).to_string(),
            member(rng),
        ],
        75 => {
            let mut command =
                vec!["ZREVRANGE".to_string(), k, (rng.below(8) as i64 - 4).to_string(), (rng.below(12) as i64 - 3).to_string()];
            if rng.below(2) == 0 {
                command.push("WITHSCORES".to_string());
            }
            command
        }
        76..=78 => {
            let low = rng.pick(&["-inf", "-3", "(-2", "0", "(0", "1"]).to_string();
            let high = rng.pick(&["+inf", "4", "(4", "2", "(1", "0"]).to_string();
            let mut command = if rng.below(2) == 0 {
                vec!["ZRANGEBYSCORE".to_string(), k, low, high]
            } else {
                vec!["ZREVRANGEBYSCORE".to_string(), k, high, low]
            };
            if rng.below(2) == 0 {
                command.push("WITHSCORES".to_string());
            }
            if rng.below(2) == 0 {
                command.extend(vec!["LIMIT".to_string(), rng.below(4).to_string(), (rng.below(6) as i64 - 1).to_string()]);
            }
            command
        }
        79 => vec![
            "ZCOUNT".to_string(),
            k,
            rng.pick(&["-inf", "-3", "(-2", "0"]).to_string(),
            rng.pick(&["+inf", "4", "(4", "2"]).to_string(),
        ],
        80 => vec!["ZRANK".to_string(), k, member(rng)],
        81 => {
            let mut command = words(&["XREVRANGE", &k, "+", "-"]);
            if rng.below(2) == 0 {
                command.extend(vec!["COUNT".to_string(), rng.below(4).to_string()]);
            }
            command
        }
        82 => {
            let mut command = vec!["UNLINK".to_string(), k];
            for _ in 0..rng.below(3) {
                command.push(key(rng));
            }
            command
        }
        _ => words(&[rng.pick(&["DBSIZE", "PING", "DBSIZE"])]),
    };
    // These take the key alone.
    match command[0].as_str() {
        "XLEN" | "ZCARD" | "HLEN" => command.truncate(2),
        _ => {}
    }
    command
}

/// Everything the database holds, as the commands show it.
async fn contents(db: &Db) -> Vec<(String, Response)> {
    let mut out = Vec::new();
    out.push(("DBSIZE".to_string(), db.run(&["DBSIZE"]).await));
    for key in KEYS {
        let kind = match db.run(&["TYPE", key]).await {
            Response::String(Some(kind)) => kind,
            other => panic!("TYPE {}: {:?}", key, other),
        };
        let reads: Vec<Vec<&str>> = match kind.as_str() {
            "none" => vec![],
            "string" => vec![vec!["GET", key]],
            "list" => vec![vec!["LRANGE", key, "0", "-1"], vec!["LLEN", key]],
            "set" => vec![vec!["SMEMBERS", key], vec!["SCARD", key]],
            "hash" => vec![vec!["HGETALL", key], vec!["HLEN", key]],
            "zset" => vec![vec!["ZRANGE", key, "0", "-1", "WITHSCORES"], vec!["ZCARD", key]],
            "stream" => vec![vec!["XRANGE", key, "-", "+"], vec!["XLEN", key]],
            "json" | "ReJSON-RL" => vec![vec!["JSON.GET", key, "$"]],
            other => panic!("{} has the unknown type {}", key, other),
        };
        out.push((format!("TYPE {}", key), text(&kind)));
        out.push((format!("PEXPIRETIME {}", key), db.run(&["PEXPIRETIME", key]).await));
        for read in reads {
            out.push((read.join(" "), db.run(&read).await));
        }
    }
    out
}

/// What a run of the differential test covered.
#[derive(Debug, Default)]
struct Coverage {
    transactions: usize,
    commands: usize,
    error_replies: usize,
    conversions: u64,
    emptied: u64,
    teardowns: u64,
    sweeper_removals: u64,
}

async fn differential_run(seed: u64, options: StorageOptions, rounds: usize) -> Coverage {
    // One clock for both databases: both see the same time throughout.
    let clock = Arc::new(ManualClock::new(T0));
    let transactional = Db::with(options.clone(), clock.clone());
    let plain = Db::with(options, clock.clone());
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut coverage = Coverage::default();

    for round in 0..rounds {
        let size = 1 + rng.below(14) as usize;
        let commands: Vec<Vec<String>> = (0..size).map(|_| random_command(&mut rng)).collect();
        // A command that does not parse cannot be queued; it is left out
        // of both runs.
        let commands: Vec<&Vec<String>> = commands.iter().filter(|args| request(args).is_ok()).collect();
        let requests: Vec<Request> = commands.iter().map(|args| request(args).unwrap()).collect();

        let outcome = transactional.executor.transaction(requests, None).await.unwrap();
        let TransactionOutcome::Executed(replies) = outcome else { panic!("a transaction without a watch was aborted") };
        assert_eq!(replies.len(), commands.len());
        for (index, (args, reply)) in commands.iter().zip(&replies).enumerate() {
            let expected = plain.run(args).await;
            assert_eq!(
                reply, &expected,
                "seed {} round {}: command {} of {:?} replied differently inside the transaction",
                seed, round, index, commands
            );
            coverage.error_replies += usize::from(matches!(reply, Response::Error(_)));
        }
        coverage.transactions += 1;
        coverage.commands += commands.len();

        if round % 25 == 24 || round + 1 == rounds {
            let (left, right) = (contents(&transactional).await, contents(&plain).await);
            assert_eq!(left, right, "seed {} round {}: the contents differ", seed, round);
            transactional.check(&format!("seed {} round {}", seed, round));
        }
        // Time passes between transactions, so that keys expire; now and
        // then the sweeper removes them, on both sides.
        clock.advance(rng.below(900));
        if rng.below(10) == 0 {
            let swept = transactional.executor.sweep_expired(1000).await.unwrap();
            let swept_plain = plain.executor.sweep_expired(1000).await.unwrap();
            assert_eq!(swept.removed, swept_plain.removed, "seed {} round {}", seed, round);
            coverage.sweeper_removals += swept.removed;
        }
    }

    plain.check("the plain side");
    let counters = transactional.storage.format2_counters().unwrap();
    let plain_counters = plain.storage.format2_counters().unwrap();
    // What a batch did is counted the same whether it was written alone
    // or as part of a transaction.
    assert_eq!(
        (counters.conversions, counters.emptied, counters.teardowns),
        (plain_counters.conversions, plain_counters.emptied, plain_counters.teardowns),
        "seed {}",
        seed
    );
    assert_eq!(transactional.storage.format(), plain.storage.format());
    coverage.conversions = counters.conversions;
    coverage.emptied = counters.emptied;
    coverage.teardowns = counters.teardowns;

    // And what is on disk is the same, record for record, by the digest
    // of the migration tool.
    let ((left, _left_dir), (right, _right_dir)) = (transactional.close(), plain.close());
    let (left, right) = (check_database(&left).unwrap(), check_database(&right).unwrap());
    assert!(left.is_clean() && right.is_clean(), "{:?} {:?}", left.problems, right.problems);
    assert_eq!(left.digest, right.digest, "seed {}: the digests differ", seed);
    assert_eq!(left.marker, right.marker);
    coverage
}

#[tokio::test]
async fn a_transaction_replies_and_writes_what_its_commands_would_alone() {
    let medium = StorageOptions { inline_max_entries: 12, inline_max_bytes: 400, ..StorageOptions::default() };
    let mut total = Coverage::default();
    for (seed, options, rounds) in [
        (1, small_options(), 500),
        (2, small_options(), 500),
        (3, medium.clone(), 500),
        (0x00D1_5CDB, small_options(), 500),
        (20_260_101, medium, 500),
        (7, StorageOptions::default(), 300),
    ] {
        let coverage = differential_run(seed, options, rounds).await;
        total.transactions += coverage.transactions;
        total.commands += coverage.commands;
        total.error_replies += coverage.error_replies;
        total.conversions += coverage.conversions;
        total.emptied += coverage.emptied;
        total.teardowns += coverage.teardowns;
        total.sweeper_removals += coverage.sweeper_removals;
    }
    println!("{:?}", total);
    // The run must have gone where the overlay matters.
    assert!(total.commands > 15_000, "{:?}", total);
    assert!(total.conversions > 150, "{:?}", total);
    assert!(total.emptied > 20, "{:?}", total);
    assert!(total.teardowns > 100, "{:?}", total);
    assert!(total.error_replies > 500, "{:?}", total);
    assert!(total.sweeper_removals > 20, "{:?}", total);
}

/// Transactions written to go through the places where a later command
/// must see what an earlier one of the same transaction did.
#[tokio::test]
async fn a_transaction_sees_its_own_writes_in_every_encoding() {
    let numbers: Vec<String> = (0..9).map(|i| format!("n{}", i)).collect();
    let n: Vec<&str> = numbers.iter().map(String::as_str).collect();
    let join = |head: &[&'static str], tail: &[&str]| -> Vec<String> {
        head.iter().chain(tail.iter()).map(|part| part.to_string()).collect()
    };
    let scored: Vec<String> = n.iter().enumerate().flat_map(|(i, m)| [(9 - i).to_string(), m.to_string()]).collect();
    let scored: Vec<&str> = scored.iter().map(String::as_str).collect();
    let pairs: Vec<&str> = n.iter().flat_map(|m| [*m, "v"]).collect();

    // (commands run before, on both sides; the transaction)
    let cases: Vec<(Vec<Vec<String>>, Vec<Vec<String>>)> = vec![
        // A list becomes per-element, is read, popped from both ends,
        // deleted and made again, all in one transaction.
        (
            vec![],
            vec![
                join(&["RPUSH", "l"], &n),
                words(&["LRANGE", "l", "0", "-1"]),
                words(&["LPOP", "l", "2"]),
                words(&["RPOP", "l"]),
                words(&["LRANGE", "l", "1", "-2"]),
                words(&["LPUSH", "l", "front"]),
                words(&["LLEN", "l"]),
                words(&["DEL", "l"]),
                words(&["LRANGE", "l", "0", "-1"]),
                join(&["RPUSH", "l"], &n[..6]),
                words(&["LRANGE", "l", "0", "-1"]),
                words(&["TYPE", "l"]),
                words(&["DBSIZE"]),
            ],
        ),
        // A per-element set that exists already: the transaction's adds
        // and removes are merged with what the database holds.
        (
            vec![join(&["SADD", "s"], &n)],
            vec![
                words(&["SREM", "s", "n0", "n4", "n8"]),
                words(&["SADD", "s", "a", "n4", "zz", "n10"]),
                words(&["SMEMBERS", "s"]),
                words(&["SSCAN", "s", "0", "COUNT", "3"]),
                words(&["SISMEMBER", "s", "n0"]),
                words(&["SISMEMBER", "s", "zz"]),
                words(&["SCARD", "s"]),
                join(&["SREM", "s", "a", "zz", "n10"], &n),
                words(&["EXISTS", "s"]),
                words(&["SADD", "s", "again"]),
                words(&["SMEMBERS", "s"]),
            ],
        ),
        // A sorted set: the score index is scanned in both directions.
        (
            vec![join(&["ZADD", "z"], &scored)],
            vec![
                words(&["ZADD", "z", "100", "n0", "-5", "new", "5", "n4"]),
                words(&["ZREM", "z", "n8", "n1"]),
                words(&["ZRANGE", "z", "0", "-1", "WITHSCORES"]),
                words(&["ZRANGE", "z", "-3", "-1"]),
                words(&["ZRANGE", "z", "2", "4", "WITHSCORES"]),
                words(&["ZSCORE", "z", "n0"]),
                words(&["ZSCAN", "z", "0", "COUNT", "4"]),
                words(&["ZCARD", "z"]),
                words(&["SET", "z", "now a string"]),
                words(&["GET", "z"]),
                join(&["ZADD", "z2"], &scored),
                words(&["ZRANGE", "z2", "0", "-1", "WITHSCORES"]),
            ],
        ),
        // A hash that grows past the threshold inside the transaction.
        (
            vec![words(&["HSET", "h", "a", "1", "b", "2"])],
            vec![
                join(&["HSET", "h"], &pairs),
                words(&["HGETALL", "h"]),
                words(&["HDEL", "h", "a", "n3"]),
                words(&["HMGET", "h", "a", "b", "n3", "n4"]),
                words(&["HSCAN", "h", "0", "COUNT", "5"]),
                words(&["HLEN", "h"]),
                words(&["EXPIRE", "h", "100"]),
                words(&["TTL", "h"]),
                words(&["HSET", "h", "late", "x"]),
                words(&["TTL", "h"]),
                words(&["PERSIST", "h"]),
                words(&["TTL", "h"]),
            ],
        ),
        // A stream, and expiry commands on keys the transaction made.
        (
            vec![],
            vec![
                words(&["XADD", "x", "1-1", "f", "v"]),
                words(&["XADD", "x", "*", "a", "1", "b", "2"]),
                words(&["XADD", "x", "*", "c", "3"]),
                words(&["XADD", "x", "*", "c", "4"]),
                words(&["XADD", "x", "*", "c", "5"]),
                words(&["XADD", "x", "*", "c", "6"]),
                words(&["XRANGE", "x", "-", "+"]),
                words(&["XLEN", "x"]),
                words(&["SET", "t", "v", "EX", "10"]),
                words(&["TTL", "t"]),
                words(&["SET", "t", "w", "KEEPTTL"]),
                words(&["PTTL", "t"]),
                words(&["GETEX", "t", "PERSIST"]),
                words(&["TTL", "t"]),
                words(&["PEXPIRE", "x", "0"]),
                words(&["XLEN", "x"]),
                words(&["EXISTS", "x", "t"]),
                words(&["GETDEL", "t"]),
                words(&["DBSIZE"]),
            ],
        ),
        // A key that has expired, and whose record is still there, is
        // replaced; JSON; strings.
        (
            vec![join(&["RPUSH", "old"], &n), words(&["PEXPIRE", "old", "1"]), words(&["SET", "gone", "v", "PX", "1"])],
            vec![
                words(&["DBSIZE"]),
                words(&["LLEN", "old"]),
                words(&["SADD", "old", "now", "a", "set"]),
                words(&["TYPE", "old"]),
                words(&["APPEND", "gone", "fresh"]),
                words(&["TTL", "gone"]),
                words(&["JSON.SET", "j", "$", "{\"a\":[1,2]}"]),
                words(&["JSON.GET", "j", "$"]),
                words(&["JSON.DEL", "j", "$"]),
                words(&["JSON.GET", "j", "$"]),
                words(&["MSET", "a", "1", "b", "2", "old", "3"]),
                words(&["MGET", "a", "b", "old", "j"]),
                words(&["INCRBY", "a", "41"]),
                words(&["DBSIZE"]),
            ],
        ),
    ];

    for (index, (before, transaction)) in cases.iter().enumerate() {
        let clock = Arc::new(ManualClock::new(T0));
        let transactional = Db::with(small_options(), clock.clone());
        let plain = Db::with(small_options(), clock.clone());
        for args in before {
            assert_eq!(transactional.run(args).await, plain.run(args).await, "case {}: {:?}", index, args);
        }
        // The expiry times of the commands run before have passed.
        clock.advance(10);
        let requests: Vec<Request> = transaction.iter().map(|args| request(args).unwrap()).collect();
        let outcome = transactional.executor.transaction(requests, None).await.unwrap();
        let TransactionOutcome::Executed(replies) = outcome else { panic!("aborted") };
        for (args, reply) in transaction.iter().zip(&replies) {
            let expected = plain.run(args).await;
            assert!(!matches!(expected, Response::Error(_)), "case {}: {:?} is an error: {:?}", index, args, expected);
            assert_eq!(reply, &expected, "case {}: {:?}", index, args);
        }
        transactional.check(&format!("case {}", index));
        let counters = (transactional.storage.format2_counters().unwrap(), plain.storage.format2_counters().unwrap());
        assert_eq!(
            (counters.0.conversions, counters.0.emptied, counters.0.teardowns),
            (counters.1.conversions, counters.1.emptied, counters.1.teardowns),
            "case {}",
            index
        );
        let ((left, _left_dir), (right, _right_dir)) = (transactional.close(), plain.close());
        assert_eq!(check_database(&left).unwrap().digest, check_database(&right).unwrap().digest, "case {}", index);
    }
}

// ---------------------------------------------------------------------------
// Isolation
// ---------------------------------------------------------------------------

const ACCOUNTS: usize = 8;
const OPENING_BALANCE: i64 = 1000;

fn account(index: usize) -> String {
    format!("account:{}", index)
}

fn int_of(value: &Value) -> i64 {
    match value {
        Value::Int(value) => *value,
        Value::Bulk(_) => value.text().parse().unwrap(),
        other => panic!("not a number: {:?}", other),
    }
}

/// Moves amounts between accounts until `transfers` have gone through, and
/// returns what it did to each account.
async fn transfer_client(mut client: Client, seed: u64, transfers: usize, with_watch: bool) -> (Vec<i64>, u64) {
    let mut rng = Rng(seed);
    let mut deltas = vec![0i64; ACCOUNTS];
    let mut retries = 0u64;
    for round in 0..transfers {
        let from = rng.below(ACCOUNTS as u64) as usize;
        let to = (from + 1 + rng.below(ACCOUNTS as u64 - 1) as usize) % ACCOUNTS;
        let amount = 1 + rng.below(20) as i64;
        let (from_key, to_key) = (account(from), account(to));
        if with_watch {
            // Read, compute, write: correct only if nobody wrote between.
            loop {
                assert_eq!(client.call(&["WATCH", &from_key, &to_key]).await, ok());
                let balances = client.call(&["MGET", &from_key, &to_key]).await;
                let (a, b) = (int_of(&balances.items()[0]), int_of(&balances.items()[1]));
                assert_eq!(client.call(&["MULTI"]).await, ok());
                assert_eq!(client.call(&["SET", &from_key, &(a - amount).to_string()]).await, queued());
                assert_eq!(client.call(&["SET", &to_key, &(b + amount).to_string()]).await, queued());
                assert_eq!(client.call(&["HINCR-NOT-A-COMMAND"]).await.error().is_empty(), false, "must be refused");
                // The refused command spoilt this one: it must not run.
                assert_eq!(client.call(&["EXEC"]).await, error(EXECABORT));
                // Again, without the mistake.
                assert_eq!(client.call(&["WATCH", &from_key, &to_key]).await, ok());
                let balances = client.call(&["MGET", &from_key, &to_key]).await;
                let (a, b) = (int_of(&balances.items()[0]), int_of(&balances.items()[1]));
                assert_eq!(client.call(&["MULTI"]).await, ok());
                assert_eq!(client.call(&["SET", &from_key, &(a - amount).to_string()]).await, queued());
                assert_eq!(client.call(&["SET", &to_key, &(b + amount).to_string()]).await, queued());
                assert_eq!(client.call(&["RPUSH", "log", &format!("{}:{}", seed, round)]).await, queued());
                assert_eq!(client.call(&["INCR", "transfers"]).await, queued());
                match client.call(&["EXEC"]).await {
                    Value::NilArray => retries += 1,
                    Value::Array(replies) => {
                        assert_eq!(replies.len(), 4);
                        break;
                    }
                    other => panic!("EXEC answered {:?}", other),
                }
            }
        } else {
            // The whole transfer in one write, as a pipeline sends it.
            let mut pipeline = wire::resp(&["MULTI"]);
            pipeline.extend(wire::resp(&["DECRBY", &from_key, &amount.to_string()]));
            pipeline.extend(wire::resp(&["INCRBY", &to_key, &amount.to_string()]));
            pipeline.extend(wire::resp(&["RPUSH", "log", &format!("{}:{}", seed, round)]));
            pipeline.extend(wire::resp(&["INCR", "transfers"]));
            pipeline.extend(wire::resp(&["EXEC"]));
            client.send(&pipeline).await;
            assert_eq!(client.read().await, Some(ok()));
            for _ in 0..4 {
                assert_eq!(client.read().await, Some(queued()));
            }
            assert_eq!(client.read().await.unwrap().items().len(), 4);
        }
        deltas[from] -= amount;
        deltas[to] += amount;
    }
    (deltas, retries)
}

/// Checks, until told to stop, that no reader ever sees half a transfer.
async fn reading_client(mut client: Client, transactional: bool, stop: Arc<AtomicBool>) -> u64 {
    let keys: Vec<String> = (0..ACCOUNTS).map(account).collect();
    let mut mget = vec!["MGET"];
    mget.extend(keys.iter().map(String::as_str));
    let mut reads = 0;
    while !stop.load(Ordering::SeqCst) {
        let balances = if transactional {
            // Several commands: one moment only inside a transaction.
            assert_eq!(client.call(&["MULTI"]).await, ok());
            assert_eq!(client.call(&mget).await, queued());
            assert_eq!(client.call(&["LLEN", "log"]).await, queued());
            assert_eq!(client.call(&["GET", "transfers"]).await, queued());
            let replies = client.call(&["EXEC"]).await;
            let logged = int_of(&replies.items()[1]);
            let counted = match &replies.items()[2] {
                Value::Nil => 0,
                value => int_of(value),
            };
            assert_eq!(logged, counted, "the log and the counter of transfers disagree");
            replies.items()[0].clone()
        } else {
            // One command that reads every account.
            client.call(&mget).await
        };
        let total: i64 = balances.items().iter().map(int_of).sum();
        assert_eq!(total, ACCOUNTS as i64 * OPENING_BALANCE, "a reader saw half a transfer: {:?}", balances);
        reads += 1;
    }
    reads
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_reader_sees_half_a_transaction_and_no_transfer_is_lost() {
    for kind in KINDS {
        let server = wire::start(kind, 2).await;
        let mut setup = server.connect().await;
        for index in 0..ACCOUNTS {
            assert_eq!(setup.call(&["SET", &account(index), &OPENING_BALANCE.to_string()]).await, ok());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for reader in 0..4 {
            readers.push(tokio::spawn(reading_client(server.connect().await, reader % 2 == 1, stop.clone())));
        }
        let mut writers = Vec::new();
        for writer in 0..6u64 {
            let client = server.connect().await;
            writers.push(tokio::spawn(transfer_client(client, 100 + writer, 120, writer % 2 == 1)));
        }
        let mut expected = vec![OPENING_BALANCE; ACCOUNTS];
        let mut retries = 0;
        for writer in writers {
            let (deltas, retried) = tokio::time::timeout(DEADLINE, writer).await.expect("a writer hung").unwrap();
            for (balance, delta) in expected.iter_mut().zip(deltas) {
                *balance += delta;
            }
            retries += retried;
        }
        stop.store(true, Ordering::SeqCst);
        let mut reads = 0;
        for reader in readers {
            reads += tokio::time::timeout(DEADLINE, reader).await.expect("a reader hung").unwrap();
        }
        assert!(reads > 0);

        // Every transfer that was acknowledged is in the balances, once:
        // a transfer computed from a balance that had changed meanwhile
        // would have overwritten another one.
        for (index, balance) in expected.iter().enumerate() {
            assert_eq!(int_of(&setup.call(&["GET", &account(index)]).await), *balance, "{:?} account {}", kind, index);
        }
        assert_eq!(int_of(&setup.call(&["GET", "transfers"]).await), 6 * 120);
        assert_eq!(setup.call(&["LLEN", "log"]).await, Value::Int(6 * 120));
        let stats = server.executor.metrics().transaction_stats();
        assert_eq!(stats.aborted_by_watch, retries, "{:?}", kind);
        assert_eq!(stats.discarded_by_errors, 3 * 120 + retries);
        println!("{:?}: {} consistent reads, {} transfers retried after a watched key changed", kind, reads, retries);
        assert_eq!(server.executor.watched_keys(), 0);
        server.shut_down().await;
    }
}

// ---------------------------------------------------------------------------
// Atomicity across a crash, with the real binary
// ---------------------------------------------------------------------------

struct ServerProcess {
    child: Child,
    port: u16,
}

impl ServerProcess {
    fn start(path: &Path) -> ServerProcess {
        let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
        for (name, _) in std::env::vars() {
            if name.starts_with("DISKDB_") {
                command.env_remove(name);
            }
        }
        command
            .env("DISKDB_PATH", path)
            .env("DISKDB_PORT", "0")
            .env("DISKDB_SYNC", "always")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Owned from the start, so the child is killed if waiting for the
        // port panics.
        let mut server = ServerProcess { child: command.spawn().unwrap(), port: 0 };
        server.port = common::wait_for_tcp_port(&mut server.child, DEADLINE);
        server
    }

    fn connect(&self) -> BlockingClient {
        let stream = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        stream.set_nodelay(true).unwrap();
        BlockingClient { reader: BufReader::new(stream) }
    }

    /// SIGKILL: no shutdown code runs.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A RESP client on a blocking socket.
struct BlockingClient {
    reader: BufReader<std::net::TcpStream>,
}

impl BlockingClient {
    fn send(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.reader.get_mut().write_all(data)
    }

    fn read(&mut self) -> std::io::Result<Value> {
        let closed = || std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
        let mut line = Vec::new();
        if self.reader.read_until(b'\n', &mut line)? == 0 || !line.ends_with(b"\r\n") {
            return Err(closed());
        }
        let head = String::from_utf8_lossy(&line[1..line.len() - 2]).into_owned();
        Ok(match line[0] {
            b'+' => Value::Simple(head),
            b'-' => Value::Error(head),
            b':' => Value::Int(head.parse().unwrap()),
            b'$' => {
                let len: i64 = head.parse().unwrap();
                if len < 0 {
                    Value::Nil
                } else {
                    let mut data = vec![0; len as usize + 2];
                    self.reader.read_exact(&mut data)?;
                    data.truncate(len as usize);
                    Value::Bulk(data)
                }
            }
            b'*' => {
                let count: i64 = head.parse().unwrap();
                if count < 0 {
                    Value::NilArray
                } else {
                    let mut items = Vec::new();
                    for _ in 0..count {
                        items.push(self.read()?);
                    }
                    Value::Array(items)
                }
            }
            other => panic!("unexpected reply type {:?}", other as char),
        })
    }

    fn call(&mut self, args: &[&str]) -> Value {
        self.send(&wire::resp(args)).unwrap();
        self.read().unwrap()
    }
}

/// How long the list `scratch` is after transaction `index`: it is deleted
/// by every fifth transaction, and every transaction pushes six items.
fn scratch_len(index: u64) -> i64 {
    6 * (index % 5 + 1) as i64
}

/// The commands of transaction `index`: one write to a value of each type,
/// two of them to collections that grow past the inline threshold.
fn crash_transaction(index: u64) -> Vec<u8> {
    let i = index.to_string();
    let mut out = wire::resp(&["MULTI"]);
    out.extend(wire::resp(&["SET", &format!("t:{}", i), &i]));
    out.extend(wire::resp(&["RPUSH", "log", &i]));
    out.extend(wire::resp(&["HSET", "hash", &format!("f{}", i), &i]));
    out.extend(wire::resp(&["SADD", "set", &i]));
    out.extend(wire::resp(&["ZADD", "zset", &i, &format!("m{}", i)]));
    if index % 5 == 0 {
        out.extend(wire::resp(&["DEL", "scratch"]));
    } else {
        out.extend(wire::resp(&["LLEN", "scratch"]));
    }
    out.extend(wire::resp(&["RPUSH", "scratch", "a", "b", "c", "d", "e", "f"]));
    out.extend(wire::resp(&["SET", &format!("ttl:{}", i), &i, "EX", "100000"]));
    out.extend(wire::resp(&["INCR", "count"]));
    out.extend(wire::resp(&["EXEC"]));
    out
}

const CRASH_TRANSACTION_COMMANDS: usize = 9;

#[test]
fn after_kill_9_every_transaction_is_there_whole_or_not_at_all() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("db");
    // The number of transactions known to be in the database.
    let mut done = 0u64;

    for round in 0..3u64 {
        let server = ServerProcess::start(&path);
        // What the last crash left: every transaction up to some number,
        // whole, and nothing of any later one.
        let mut client = server.connect();
        let count = match client.call(&["GET", "count"]) {
            Value::Nil => 0,
            value => int_of(&value) as u64,
        };
        assert!(
            count == done || count == done + 1,
            "round {}: {} transactions were acknowledged and {} are there",
            round, done, count
        );
        assert_eq!(client.call(&["LLEN", "log"]), Value::Int(count as i64), "round {}", round);
        let log = client.call(&["LRANGE", "log", "0", "-1"]);
        for (index, item) in log.items().iter().enumerate() {
            assert_eq!(item.text(), index.to_string(), "round {}", round);
        }
        assert_eq!(client.call(&["HLEN", "hash"]), Value::Int(count as i64), "round {}", round);
        assert_eq!(client.call(&["SCARD", "set"]), Value::Int(count as i64), "round {}", round);
        assert_eq!(client.call(&["ZCARD", "zset"]), Value::Int(count as i64), "round {}", round);
        if count > 0 {
            assert_eq!(client.call(&["LLEN", "scratch"]), Value::Int(scratch_len(count - 1)), "round {}", round);
            assert_eq!(client.call(&["GET", &format!("t:{}", count - 1)]).text(), (count - 1).to_string());
            assert!(client.call(&["TTL", &format!("ttl:{}", count - 1)]).int() > 0);
        }
        for missing in [format!("t:{}", count), format!("ttl:{}", count)] {
            assert_eq!(client.call(&["EXISTS", &missing]), Value::Int(0), "round {}: {}", round, missing);
        }
        assert_eq!(client.call(&["HEXISTS", "hash", &format!("f{}", count)]), Value::Int(0));
        // Every key of every transaction, and no other.
        assert_eq!(client.call(&["DBSIZE"]), Value::Int(if count == 0 { 0 } else { 2 * count as i64 + 6 }));
        done = count;

        // A stream of transactions, cut by SIGKILL once enough of them
        // have been acknowledged.
        let acknowledged = Arc::new(AtomicU64::new(done));
        let progress = acknowledged.clone();
        let mut writer_client = server.connect();
        let writer = std::thread::spawn(move || {
            let mut index = progress.load(Ordering::SeqCst);
            loop {
                if writer_client.send(&crash_transaction(index)).is_err() {
                    return;
                }
                for _ in 0..CRASH_TRANSACTION_COMMANDS + 1 {
                    match writer_client.read() {
                        Ok(Value::Simple(_)) => {}
                        Ok(other) => panic!("transaction {} was answered {:?}", index, other),
                        Err(_) => return,
                    }
                }
                match writer_client.read() {
                    Ok(Value::Array(replies)) => {
                        assert_eq!(replies.len(), CRASH_TRANSACTION_COMMANDS);
                        assert_eq!(replies[CRASH_TRANSACTION_COMMANDS - 1], Value::Int(index as i64 + 1));
                    }
                    Ok(other) => panic!("EXEC {} was answered {:?}", index, other),
                    Err(_) => return,
                }
                index += 1;
                progress.store(index, Ordering::SeqCst);
            }
        });
        let target = done + 90 + 40 * round;
        let started = Instant::now();
        while acknowledged.load(Ordering::SeqCst) < target {
            assert!(started.elapsed() < DEADLINE, "round {}: the transactions did not go through", round);
            assert!(!writer.is_finished(), "round {}: the writer stopped before the crash", round);
            std::thread::sleep(Duration::from_millis(2));
        }
        server.kill();
        writer.join().unwrap();
        done = acknowledged.load(Ordering::SeqCst);
        assert!(done >= target);
    }

    // The last crash, and the records themselves.
    let outcome = check_database(&path).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.problems);
    let storage = RocksDBStorage::with_options(&path, &StorageOptions::default()).unwrap();
    let report = storage.check().unwrap().unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    // The collections grew past the inline threshold on the way.
    assert!(report.per_element_collections >= 4, "{:?}", report.per_element_collections);
    let executor = CommandExecutor::new(Arc::new(storage) as Arc<dyn Storage>);
    let count = match tokio::runtime::Runtime::new().unwrap().block_on(executor.execute(Request::Get { key: "count".to_string() })) {
        Ok(Response::String(Some(count))) => count.parse::<u64>().unwrap(),
        other => panic!("GET count: {:?}", other),
    };
    assert!(count == done || count == done + 1, "{} acknowledged, {} there", done, count);
}

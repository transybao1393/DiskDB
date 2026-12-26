//! Regression tests for bugs fixed in the command, protocol and data layers.

use diskdb::clock::ManualClock;
use diskdb::commands::CommandExecutor;
use diskdb::protocol::{Request, Response};
use diskdb::storage::rocksdb_storage::RocksDBStorage;
use std::sync::Arc;
use tempfile::TempDir;

fn executor() -> (TempDir, Arc<CommandExecutor>) {
    let dir = TempDir::new().unwrap();
    let storage = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
    (dir, Arc::new(CommandExecutor::new(storage)))
}

async fn run(executor: &CommandExecutor, cmd: &str) -> Response {
    match Request::parse(cmd) {
        Ok(request) => match executor.execute(request).await {
            Ok(response) => response,
            Err(e) => Response::Error(e.to_string()),
        },
        Err(e) => Response::Error(e.to_string()),
    }
}

fn strings(items: &[&str]) -> Response {
    Response::Array(items.iter().map(|s| Response::String(Some(s.to_string()))).collect())
}

fn is_error(response: &Response, needle: &str) -> bool {
    matches!(response, Response::Error(msg) if msg.contains(needle))
}

#[test]
fn array_replies_are_one_item_per_line_without_blank_lines() {
    assert_eq!(strings(&["a", "b", "c"]).to_string(), "a\nb\nc\n");
    assert_eq!(Response::Array(vec![]).to_string(), "(empty array)\n");
}

#[tokio::test]
async fn range_with_start_after_stop_is_empty_instead_of_panicking() {
    let (_dir, ex) = executor();
    run(&ex, "RPUSH l a b c d e").await;
    assert_eq!(run(&ex, "LRANGE l 3 1").await, Response::Array(vec![]));
    assert_eq!(run(&ex, "LRANGE l -1 -3").await, Response::Array(vec![]));
    assert_eq!(run(&ex, "LRANGE l 10 20").await, Response::Array(vec![]));
    assert_eq!(run(&ex, "LRANGE l -100 1").await, strings(&["a", "b"]));
    assert_eq!(run(&ex, "LRANGE l 3 9223372036854775807").await, strings(&["d", "e"]));
    assert_eq!(run(&ex, "LRANGE l -2 -1").await, strings(&["d", "e"]));

    run(&ex, "ZADD z 1 a 2 b 3 c").await;
    assert_eq!(run(&ex, "ZRANGE z 2 0").await, Response::Array(vec![]));
    assert_eq!(run(&ex, "ZRANGE z 0 -1").await, strings(&["a", "b", "c"]));
}

#[tokio::test]
async fn nan_scores_are_rejected_and_equal_scores_sort_by_member() {
    let (_dir, ex) = executor();
    for nan in ["nan", "NaN", "-nan", "+NaN"] {
        let reply = run(&ex, &format!("ZADD z {} m", nan)).await;
        assert_eq!(reply, Response::Error("ERR value is not a valid float".into()), "{}", nan);
    }
    // One NaN refuses the whole command.
    assert!(is_error(&run(&ex, "ZADD z 1 a nan m").await, "not a valid float"));
    assert_eq!(run(&ex, "TYPE z").await, Response::String(Some("none".into())));
    // A request built without the parser is checked by the executor.
    let direct = Request::ZAdd { key: "z".into(), members: vec![(f64::NAN, "m".into())] };
    assert_eq!(ex.execute(direct).await.unwrap(), Response::Error("ERR value is not a valid float".into()));
    // Infinities are scores.
    assert_eq!(run(&ex, "ZADD inf inf top -inf bottom").await, Response::Integer(2));
    assert_eq!(run(&ex, "ZRANGE inf 0 -1 WITHSCORES").await, strings(&["bottom", "-inf", "top", "inf"]));
    run(&ex, "ZADD z 1 b 1 a 0 c").await;
    assert_eq!(run(&ex, "ZRANGE z 0 -1").await, strings(&["c", "a", "b"]));
    assert!(is_error(&run(&ex, "ZRANGE z 0 -1 BOGUS").await, "WITHSCORES"));
}

#[tokio::test]
async fn incr_reports_overflow_instead_of_panicking() {
    let (_dir, ex) = executor();
    run(&ex, "SET n 9223372036854775807").await;
    assert!(is_error(&run(&ex, "INCR n").await, "overflow"));
    assert!(is_error(&run(&ex, "DECRBY n -9223372036854775808").await, "overflow"));
    assert_eq!(run(&ex, "GET n").await, Response::String(Some("9223372036854775807".into())));
}

#[tokio::test]
async fn decrby_is_parsed() {
    let (_dir, ex) = executor();
    run(&ex, "SET n 10").await;
    assert_eq!(run(&ex, "DECRBY n 4").await, Response::Integer(6));
}

#[tokio::test]
async fn xrange_understands_minus_and_plus_and_ids_are_unique() {
    let (_dir, ex) = executor();
    let mut ids = Vec::new();
    for i in 0..5 {
        match run(&ex, &format!("XADD s * n {}", i)).await {
            Response::String(Some(id)) => ids.push(id),
            other => panic!("unexpected XADD reply: {:?}", other),
        }
    }
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 5, "auto-generated IDs must be unique: {:?}", ids);

    // Each entry is its ID followed by one field and one value.
    match run(&ex, "XRANGE s - +").await {
        Response::Array(items) => assert_eq!(items.len(), 15),
        other => panic!("unexpected XRANGE reply: {:?}", other),
    }
    match run(&ex, "XRANGE s - + COUNT 2").await {
        Response::Array(items) => assert_eq!(items.len(), 6),
        other => panic!("unexpected XRANGE reply: {:?}", other),
    }
    match run(&ex, &format!("XRANGE s {} {}", ids[1], ids[2])).await {
        Response::Array(items) => assert_eq!(items.len(), 6),
        other => panic!("unexpected XRANGE reply: {:?}", other),
    }

    // IDs compare numerically, not as text.
    run(&ex, "XADD t 9-0 a 1").await;
    run(&ex, "XADD t 10-0 a 2").await;
    match run(&ex, "XRANGE t 9-0 10-0").await {
        Response::Array(items) => assert_eq!(items.len(), 6),
        other => panic!("unexpected XRANGE reply: {:?}", other),
    }
}

#[tokio::test]
async fn json_del_only_deletes_json_keys() {
    let (_dir, ex) = executor();
    run(&ex, "SET s text").await;
    assert!(is_error(&run(&ex, "JSON.DEL s $").await, "WRONGTYPE"));
    assert_eq!(run(&ex, "GET s").await, Response::String(Some("text".into())));

    run(&ex, r#"JSON.SET j $ {"a":1}"#).await;
    assert_eq!(run(&ex, "JSON.DEL j $").await, Response::Integer(1));
    assert_eq!(run(&ex, "JSON.DEL j $").await, Response::Integer(0));
}

#[tokio::test]
async fn wrong_type_errors_use_one_message() {
    let (_dir, ex) = executor();
    run(&ex, "SET s text").await;
    for cmd in ["LPUSH s a", "LPOP s", "SADD s a", "HSET s f v", "ZADD s 1 a", "XADD s * f v", "LRANGE s 0 -1"] {
        match run(&ex, cmd).await {
            Response::Error(msg) => assert!(msg.starts_with("WRONGTYPE"), "{} -> {}", cmd, msg),
            other => panic!("{} should fail, got {:?}", cmd, other),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_updates_to_one_key_are_not_lost() {
    let (_dir, ex) = executor();
    let mut tasks = Vec::new();
    for t in 0..16 {
        let ex = ex.clone();
        tasks.push(tokio::spawn(async move {
            for i in 0..200 {
                run(&ex, "INCR counter").await;
                run(&ex, &format!("RPUSH list {}-{}", t, i)).await;
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(run(&ex, "GET counter").await, Response::String(Some("3200".into())));
    assert_eq!(run(&ex, "LLEN list").await, Response::Integer(3200));
}

const INVALID_ID: &str = "ERR Invalid stream ID specified as stream command argument";
const ID_TOO_SMALL: &str = "ERR The ID specified in XADD is equal or smaller than the target stream top item";
const ID_ZERO: &str = "ERR The ID specified in XADD must be greater than 0-0";
const ID_EXHAUSTED: &str = "ERR The stream has exhausted the last possible ID, unable to add more items";

fn executor_at(now_ms: u64) -> (TempDir, Arc<ManualClock>, CommandExecutor) {
    let dir = TempDir::new().unwrap();
    let storage = Arc::new(RocksDBStorage::new(dir.path()).unwrap());
    let clock = Arc::new(ManualClock::new(now_ms));
    let executor = CommandExecutor::with_clock(storage, clock.clone());
    (dir, clock, executor)
}

fn text(value: &str) -> Response {
    Response::String(Some(value.to_string()))
}

fn failure(message: &str) -> Response {
    Response::Error(message.to_string())
}

#[tokio::test]
async fn xadd_ids_follow_the_redis_rule_on_the_line_protocol() {
    let (_dir, clock, ex) = executor_at(1_000);

    // Automatic IDs come from the clock and never go back.
    assert_eq!(run(&ex, "XADD s * f v").await, text("1000-0"));
    assert_eq!(run(&ex, "XADD s * f v").await, text("1000-1"));
    clock.advance(1);
    assert_eq!(run(&ex, "XADD s * f v").await, text("1001-0"));
    clock.set(5);
    assert_eq!(run(&ex, "XADD s * f v").await, text("1001-1"));

    // Explicit IDs must be greater than the last one.
    assert_eq!(run(&ex, "XADD s 1001-1 f v").await, failure(ID_TOO_SMALL));
    assert_eq!(run(&ex, "XADD s 1000-9 f v").await, failure(ID_TOO_SMALL));
    assert_eq!(run(&ex, "XADD s 1001 f v").await, failure(ID_TOO_SMALL));
    assert_eq!(run(&ex, "XADD s 1001-2 f v").await, text("1001-2"));
    // `<ms>` alone is `<ms>-0`; `<ms>-*` takes the next sequence number.
    assert_eq!(run(&ex, "XADD s 1002 f v").await, text("1002-0"));
    assert_eq!(run(&ex, "XADD s 1002-* f v").await, text("1002-1"));
    assert_eq!(run(&ex, "XADD s 1005-* f v").await, text("1005-0"));
    assert_eq!(run(&ex, "XADD s 1004-* f v").await, failure(ID_TOO_SMALL));
    // Leading zeros and `+` are accepted; the canonical form is stored.
    assert_eq!(run(&ex, "XADD s 001006-01 f v").await, text("1006-1"));
    assert_eq!(run(&ex, "XADD s +1007-+2 f v").await, text("1007-2"));

    assert_eq!(run(&ex, "XADD s 0-0 f v").await, failure(ID_ZERO));
    assert_eq!(run(&ex, "XADD new 0-0 f v").await, failure(ID_ZERO));
    assert_eq!(run(&ex, "XADD new 0 f v").await, failure(ID_ZERO));
    for invalid in ["abc", "1-2-3", "-5", "5-", "+", "-", "**", "1008-x", "18446744073709551616-0", "1008--1", "(1008-1"] {
        assert_eq!(run(&ex, &format!("XADD s {} f v", invalid)).await, failure(INVALID_ID), "{}", invalid);
        assert_eq!(run(&ex, &format!("XADD new {} f v", invalid)).await, failure(INVALID_ID), "{}", invalid);
    }
    assert_eq!(run(&ex, "TYPE new").await, text("none"));

    assert_eq!(run(&ex, "XLEN s").await, Response::Integer(10));
    let ids = |reply: Response| -> Vec<String> {
        match reply {
            Response::Array(items) => items
                .chunks(3)
                .map(|entry| match &entry[0] {
                    Response::String(Some(id)) => id.clone(),
                    other => panic!("not an ID: {:?}", other),
                })
                .collect(),
            other => panic!("unexpected XRANGE reply: {:?}", other),
        }
    };
    assert_eq!(
        ids(run(&ex, "XRANGE s - +").await),
        ["1000-0", "1000-1", "1001-0", "1001-1", "1001-2", "1002-0", "1002-1", "1005-0", "1006-1", "1007-2"]
    );
    // `<ms>` as a start is `<ms>-0`, as an end the whole millisecond.
    assert_eq!(ids(run(&ex, "XRANGE s 1001 1001").await), ["1001-0", "1001-1", "1001-2"]);
    assert_eq!(ids(run(&ex, "XRANGE s 1001-2 1002").await), ["1001-2", "1002-0", "1002-1"]);
    assert_eq!(ids(run(&ex, "XRANGE s 01005 +1006-01").await), ["1005-0", "1006-1"]);
    assert_eq!(ids(run(&ex, "XRANGE s 1006 + COUNT 1").await), ["1006-1"]);
    assert_eq!(run(&ex, "XRANGE s 1002 1001").await, Response::Array(vec![]));
    // An invalid bound is an error whatever the key holds.
    run(&ex, "SET text x").await;
    for key in ["s", "missing", "text"] {
        for (start, end) in [("abc", "+"), ("-", "abc"), ("1-2-3", "+"), ("-", "5-*"), ("*", "+"), ("-", "18446744073709551616")] {
            let reply = run(&ex, &format!("XRANGE {} {} {}", key, start, end)).await;
            assert_eq!(reply, failure(INVALID_ID), "XRANGE {} {} {}", key, start, end);
        }
    }
    assert!(is_error(&run(&ex, "XRANGE text - +").await, "WRONGTYPE"));
    assert!(is_error(&run(&ex, "XADD text 1-1 f v").await, "WRONGTYPE"));
    assert_eq!(run(&ex, "XADD text abc f v").await, failure(INVALID_ID));
}

#[tokio::test]
async fn xadd_does_not_overflow_at_the_last_sequence_number() {
    let (_dir, clock, ex) = executor_at(1_000);
    // This used to add one to the sequence number and panic or wrap.
    assert_eq!(run(&ex, "XADD s 1000-18446744073709551615 f v").await, text("1000-18446744073709551615"));
    assert_eq!(run(&ex, "XADD s * f v").await, text("1001-0"));
    clock.set(900);
    assert_eq!(run(&ex, "XADD s 2000-18446744073709551615 f v").await, text("2000-18446744073709551615"));
    assert_eq!(run(&ex, "XADD s 2000-* f v").await, failure(ID_TOO_SMALL));
    assert_eq!(run(&ex, "XADD s * f v").await, text("2001-0"));

    // The greatest possible ID ends the stream.
    assert_eq!(
        run(&ex, "XADD s 18446744073709551615-18446744073709551614 f v").await,
        text("18446744073709551615-18446744073709551614")
    );
    assert_eq!(run(&ex, "XADD s * f v").await, text("18446744073709551615-18446744073709551615"));
    for id in ["*", "18446744073709551615-*", "3000-0"] {
        assert_eq!(run(&ex, &format!("XADD s {} f v", id)).await, failure(ID_EXHAUSTED), "{}", id);
    }
    assert_eq!(run(&ex, "XLEN s").await, Response::Integer(6));
    // Deleting the stream starts again.
    assert_eq!(run(&ex, "DEL s").await, Response::Integer(1));
    assert_eq!(run(&ex, "XADD s * f v").await, text("900-0"));
}

#[tokio::test]
async fn del_counts_each_key_once_and_exists_counts_every_mention() {
    let (_dir, ex) = executor();
    run(&ex, "SET a 1").await;
    run(&ex, "SET b 1").await;
    assert_eq!(run(&ex, "EXISTS a a").await, Response::Integer(2));
    assert_eq!(run(&ex, "EXISTS a b a missing").await, Response::Integer(3));
    assert_eq!(run(&ex, "DEL a a").await, Response::Integer(1));
    assert_eq!(run(&ex, "EXISTS a a").await, Response::Integer(0));
    assert_eq!(run(&ex, "DEL a a").await, Response::Integer(0));
    run(&ex, "SET a 1").await;
    assert_eq!(run(&ex, "DEL b a b missing a b").await, Response::Integer(2));
    assert_eq!(run(&ex, "EXISTS a b").await, Response::Integer(0));
}

//! Regression tests for bugs fixed in the command, protocol and data layers.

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
    assert!(is_error(&run(&ex, "ZADD z nan m").await, "Invalid score"));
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

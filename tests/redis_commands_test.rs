//! The commands and reply shapes Redis clients expect and DiskDB did not
//! have: multi-field `HSET`, `HMGET`, `HLEN`, `MGET`, `MSET`, `DBSIZE`,
//! `STRLEN`, `SETNX`, the `NX`, `XX` and `GET` options of `SET`, the nested
//! reply of `XRANGE` and the nil array of `LPOP key count`.
//!
//! Every test runs on both servers and in both storage formats, and looks
//! at the bytes or the decoded RESP replies a client gets. With the
//! `c_parser` feature the line-protocol requests here go through the C
//! parser.

mod common;

use common::wire::{bulk, bulks, kinds_and_formats, maybe_bulks, ok, resp, start, start_with, Running, Value, KINDS};
use diskdb::protocol::{Request, SetCondition, SlowlogAction};
use diskdb::storage::v2::check::CheckReport;

const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";
const NOAUTH: &str = "NOAUTH Authentication required.";

/// The consistency checker of format 2 finds nothing wrong. `None` for a
/// format-1 database, which has no checker.
fn checked(server: &Running, context: &str) -> Option<CheckReport> {
    let report = server.storage.check().expect("the check could not run")?;
    assert!(report.problems.is_empty(), "{}: {:?}", context, report.problems);
    Some(report)
}

/// `count` field/value arguments `f000 v000 f001 v001 ...`, from `first` on.
fn field_args(first: usize, count: usize, value_prefix: &str) -> Vec<String> {
    (first..first + count).flat_map(|i| [format!("f{:03}", i), format!("{}{:03}", value_prefix, i)]).collect()
}

fn with<'a>(head: &[&'a str], tail: &'a [String]) -> Vec<&'a str> {
    head.iter().copied().chain(tail.iter().map(String::as_str)).collect()
}

#[tokio::test]
async fn xrange_replies_with_one_array_per_entry_over_resp() {
    for (kind, format) in kinds_and_formats() {
        let context = format!("{:?} format {}", kind, format);
        let server = start(kind, format).await;
        let mut c = server.connect().await;

        assert_eq!(c.call(&["XRANGE", "missing", "-", "+"]).await, Value::Array(vec![]), "{}", context);
        assert_eq!(c.call(&["XADD", "s", "1-1", "name", "a b", "n", "1"]).await, bulk("1-1"), "{}", context);
        assert_eq!(c.call(&["XADD", "s", "2-0", "only", ""]).await, bulk("2-0"), "{}", context);
        // A field whose name looks like an ID, and one field twice: in the
        // flat reply these could not be told from the next entry.
        assert_eq!(c.call(&["XADD", "s", "3-0", "9-9", "x", "f", "1", "f", "2"]).await, bulk("3-0"), "{}", context);

        // The exact bytes: an array of [id, [field, value, ...]].
        let expected = "*3\r\n\
            *2\r\n$3\r\n1-1\r\n*4\r\n$4\r\nname\r\n$3\r\na b\r\n$1\r\nn\r\n$1\r\n1\r\n\
            *2\r\n$3\r\n2-0\r\n*2\r\n$4\r\nonly\r\n$0\r\n\r\n\
            *2\r\n$3\r\n3-0\r\n*6\r\n$3\r\n9-9\r\n$1\r\nx\r\n$1\r\nf\r\n$1\r\n1\r\n$1\r\nf\r\n$1\r\n2\r\n";
        assert_eq!(c.wire(&resp(&["XRANGE", "s", "-", "+"]), expected).await, expected, "{}", context);

        let entry = |id: &str, fields: &[&str]| Value::Array(vec![bulk(id), bulks(fields)]);
        assert_eq!(
            c.call(&["XRANGE", "s", "2", "+", "COUNT", "1"]).await,
            Value::Array(vec![entry("2-0", &["only", ""])]),
            "{}",
            context
        );
        assert_eq!(c.call(&["XRANGE", "s", "+", "-"]).await, Value::Array(vec![]), "{}", context);
        assert_eq!(c.call(&["XRANGE", "s", "-", "+", "COUNT", "0"]).await, Value::Array(vec![]), "{}", context);
        assert_eq!(c.call(&["SET", "text", "v"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["XRANGE", "text", "-", "+"]).await.error(), WRONGTYPE, "{}", context);

        // A line prints the same entries as before: the ID, then each field
        // and value, one a line.
        assert_eq!(
            c.lines("XRANGE s - 2", 7).await,
            ["1-1", "name", "a b", "n", "1", "2-0", "only"],
            "{}",
            context
        );
        assert_eq!(c.read_line().await, "", "{}: the empty value of the last field", context);
        assert_eq!(c.line("XRANGE missing - +").await, "(empty array)", "{}", context);

        // A stream above the thresholds of the per-element encoding.
        for i in 0..200 {
            let id = format!("10-{}", i);
            assert_eq!(c.call(&["XADD", "big", &id, "i", &i.to_string()]).await, bulk(&id), "{}", context);
        }
        let reply = c.call(&["XRANGE", "big", "10-198", "+"]).await;
        assert_eq!(
            reply,
            Value::Array(vec![entry("10-198", &["i", "198"]), entry("10-199", &["i", "199"])]),
            "{}",
            context
        );
        assert_eq!(c.call(&["XRANGE", "big", "-", "+"]).await.items().len(), 200, "{}", context);
        if let Some(report) = checked(&server, &context) {
            assert_eq!(report.per_element_collections, 1, "{}: the large stream is stored per element", context);
        }
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn hset_sets_many_fields_in_one_command() {
    for (kind, format) in kinds_and_formats() {
        let context = format!("{:?} format {}", kind, format);
        let server = start(kind, format).await;
        let mut c = server.connect().await;

        assert_eq!(c.call(&["HSET", "h", "a", "1", "b", "2", "c", "3"]).await, Value::Int(3), "{}", context);
        // Only the new fields count; the others are updated.
        assert_eq!(c.call(&["HSET", "h", "a", "one", "d", "4"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["HSET", "h", "a", "uno"]).await, Value::Int(0), "{}", context);
        // A field given twice counts once and keeps its last value.
        assert_eq!(c.call(&["HSET", "h", "e", "first", "f", "6", "e", "last"]).await, Value::Int(2), "{}", context);
        assert_eq!(c.call(&["HLEN", "h"]).await, Value::Int(6), "{}", context);
        assert_eq!(
            c.call(&["HMGET", "h", "a", "e", "nope", "b", "a"]).await,
            maybe_bulks(&[Some("uno"), Some("last"), None, Some("2"), Some("uno")]),
            "{}",
            context
        );

        // Not whole pairs, or no pair at all.
        for args in [&["HSET", "h", "a"][..], &["HSET", "h", "a", "1", "b"], &["HSET", "h"], &["HSET"]] {
            assert!(matches!(c.call(args).await, Value::Error(_)), "{}: {:?}", context, args);
        }
        assert_eq!(c.call(&["HLEN", "h"]).await, Value::Int(6), "{}: a refused HSET set nothing", context);

        // The line protocol takes the same command.
        assert_eq!(c.line("HSET lh x 1 y 2").await, "2", "{}", context);
        assert_eq!(c.line("HSET lh x 9 z 3").await, "1", "{}", context);
        assert_eq!(c.lines("HMGET lh x y z nope", 4).await, ["9", "2", "3", "(nil)"], "{}", context);
        assert_eq!(c.line("HLEN lh").await, "3", "{}", context);
        assert!(c.line("HSET lh x 1 y").await.starts_with("ERROR: "), "{}", context);

        // Another type is refused and left alone.
        assert_eq!(c.call(&["RPUSH", "list", "item"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["HSET", "list", "a", "1", "b", "2"]).await.error(), WRONGTYPE, "{}", context);
        assert_eq!(c.call(&["HMGET", "list", "a"]).await.error(), WRONGTYPE, "{}", context);
        assert_eq!(c.call(&["HLEN", "list"]).await.error(), WRONGTYPE, "{}", context);
        assert_eq!(c.call(&["LRANGE", "list", "0", "-1"]).await, bulks(&["item"]), "{}", context);

        // A missing key.
        assert_eq!(c.call(&["HMGET", "missing", "a", "b"]).await, maybe_bulks(&[None, None]), "{}", context);
        assert_eq!(c.call(&["HLEN", "missing"]).await, Value::Int(0), "{}", context);
        assert!(matches!(c.call(&["HMGET", "h"]).await, Value::Error(_)), "{}", context);
        assert!(matches!(c.call(&["HLEN"]).await, Value::Error(_)), "{}", context);
        assert!(matches!(c.call(&["HLEN", "h", "extra"]).await, Value::Error(_)), "{}", context);
        checked(&server, &context);
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn hset_with_many_fields_crosses_the_per_element_thresholds() {
    for (kind, format) in kinds_and_formats() {
        let context = format!("{:?} format {}", kind, format);
        let server = start(kind, format).await;
        let mut c = server.connect().await;

        // 200 fields at once: more than the 128 entries a hash keeps inline.
        let first = field_args(0, 200, "v");
        assert_eq!(c.call(&with(&["HSET", "big"], &first)).await, Value::Int(200), "{}", context);
        assert_eq!(c.call(&["HLEN", "big"]).await, Value::Int(200), "{}", context);
        if let Some(report) = checked(&server, &context) {
            assert_eq!((report.per_element_collections, report.elements), (1, 200), "{}", context);
        }

        // Onto the large hash: 50 fields updated, 50 new, one given twice.
        let mut second = field_args(150, 100, "w");
        second.extend(["f150".to_string(), "last".to_string()]);
        assert_eq!(c.call(&with(&["HSET", "big"], &second)).await, Value::Int(50), "{}", context);
        assert_eq!(c.call(&["HLEN", "big"]).await, Value::Int(250), "{}", context);
        assert_eq!(
            c.call(&["HMGET", "big", "f000", "f149", "f150", "f151", "f249", "f250"]).await,
            maybe_bulks(&[Some("v000"), Some("v149"), Some("last"), Some("w151"), Some("w249"), None]),
            "{}",
            context
        );
        let all = c.call(&["HGETALL", "big"]).await;
        assert_eq!(all.items().len(), 500, "{}", context);
        if let Some(report) = checked(&server, &context) {
            assert_eq!((report.per_element_collections, report.elements), (1, 250), "{}", context);
        }

        // An inline hash that one command takes over the entry threshold.
        let small = field_args(0, 100, "v");
        assert_eq!(c.call(&with(&["HSET", "grow"], &small)).await, Value::Int(100), "{}", context);
        if let Some(report) = checked(&server, &context) {
            assert_eq!(report.per_element_collections, 1, "{}: 100 fields stay inline", context);
        }
        let more = field_args(90, 60, "w");
        assert_eq!(c.call(&with(&["HSET", "grow"], &more)).await, Value::Int(50), "{}", context);
        assert_eq!(c.call(&["HLEN", "grow"]).await, Value::Int(150), "{}", context);
        assert_eq!(
            c.call(&["HMGET", "grow", "f089", "f090", "f149"]).await,
            maybe_bulks(&[Some("v089"), Some("w090"), Some("w149")]),
            "{}",
            context
        );

        // Few fields, but more than 4096 bytes: the other threshold.
        let long = "x".repeat(2000);
        assert_eq!(c.call(&["HSET", "wide", "a", &long, "b", &long, "c", &long]).await, Value::Int(3), "{}", context);
        assert_eq!(c.call(&["HLEN", "wide"]).await, Value::Int(3), "{}", context);
        assert_eq!(c.call(&["HMGET", "wide", "b"]).await, bulks(&[&long]), "{}", context);
        if let Some(report) = checked(&server, &context) {
            assert_eq!((report.per_element_collections, report.elements), (3, 250 + 150 + 3), "{}", context);
        }

        // Emptied field by field, the large hash is gone with all it had.
        let fields: Vec<String> = (0..250).map(|i| format!("f{:03}", i)).collect();
        assert_eq!(c.call(&with(&["HDEL", "big"], &fields)).await, Value::Int(250), "{}", context);
        assert_eq!(c.call(&["EXISTS", "big"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["HLEN", "big"]).await, Value::Int(0), "{}", context);
        if let Some(report) = checked(&server, &context) {
            assert_eq!((report.per_element_collections, report.elements), (2, 150 + 3), "{}", context);
        }
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn mget_and_mset_read_and_write_many_keys() {
    for (kind, format) in kinds_and_formats() {
        let context = format!("{:?} format {}", kind, format);
        let server = start(kind, format).await;
        let mut c = server.connect().await;

        assert_eq!(c.call(&["MSET", "a", "1", "b", "two words", "c", ""]).await, ok(), "{}", context);
        assert_eq!(c.call(&["RPUSH", "list", "item"]).await, Value::Int(1), "{}", context);
        // A missing key and a key of another type are nil, not an error.
        assert_eq!(
            c.call(&["MGET", "a", "missing", "b", "list", "c", "a"]).await,
            maybe_bulks(&[Some("1"), None, Some("two words"), None, Some(""), Some("1")]),
            "{}",
            context
        );
        let expected = "*3\r\n$1\r\n1\r\n$-1\r\n$0\r\n\r\n";
        assert_eq!(c.wire(&resp(&["MGET", "a", "missing", "c"]), expected).await, expected, "{}", context);

        // A key named twice gets its last value.
        assert_eq!(c.call(&["MSET", "d", "first", "e", "5", "d", "last"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["MGET", "d", "e"]).await, bulks(&["last", "5"]), "{}", context);
        assert_eq!(c.call(&["INCR", "e"]).await, Value::Int(6), "{}", context);

        // Not whole pairs, or nothing.
        for args in [&["MSET"][..], &["MSET", "a"], &["MSET", "a", "1", "b"], &["MGET"]] {
            assert!(matches!(c.call(args).await, Value::Error(_)), "{}: {:?}", context, args);
        }

        // The line protocol.
        assert_eq!(c.line("MSET la 1 lb 2").await, "OK", "{}", context);
        assert_eq!(c.lines("MGET la nope lb", 3).await, ["1", "(nil)", "2"], "{}", context);
        assert!(c.line("MSET la 1 lb").await.starts_with("ERROR: "), "{}", context);

        // MSET replaces a value of any type, as SET does: here a set large
        // enough to be stored per element, whose elements must go with it.
        let members: Vec<String> = (0..300).map(|i| format!("m{}", i)).collect();
        assert_eq!(c.call(&with(&["SADD", "set"], &members)).await, Value::Int(300), "{}", context);
        assert_eq!(c.call(&["HSET", "hash", "f", "v"]).await, Value::Int(1), "{}", context);
        if let Some(report) = checked(&server, &context) {
            assert_eq!((report.per_element_collections, report.elements), (1, 300), "{}", context);
        }
        assert_eq!(c.call(&["MSET", "set", "now text", "hash", "too", "fresh", "new"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["MGET", "set", "hash", "fresh"]).await, bulks(&["now text", "too", "new"]), "{}", context);
        assert_eq!(c.call(&["TYPE", "set"]).await, Value::Simple("string".to_string()), "{}", context);
        assert_eq!(c.call(&["SCARD", "set"]).await.error(), WRONGTYPE, "{}", context);
        if let Some(report) = checked(&server, &context) {
            assert_eq!((report.per_element_collections, report.elements), (0, 0), "{}", context);
        }
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn mset_sets_every_key_or_none() {
    for (kind, format) in kinds_and_formats() {
        let context = format!("{:?} format {}", kind, format);
        let server = start(kind, format).await;
        let mut c = server.connect().await;
        assert_eq!(c.call(&["SET", "kept", "old"]).await, ok(), "{}", context);

        // A reserved key anywhere in the request refuses all of it.
        for args in [
            &["MSET", "kept", "new", "\0reserved", "x", "other", "y"][..],
            &["MSET", "\0reserved", "x", "kept", "new"],
            &["MSET", "other", "y", "kept", "new", "\0diskdb\0format", "x"],
        ] {
            let reply = c.call(args).await;
            assert!(reply.error().contains("reserved for internal use"), "{}: {:?}", context, reply);
            assert_eq!(c.call(&["MGET", "kept", "other"]).await, maybe_bulks(&[Some("old"), None]), "{}", context);
        }
        assert!(c.call(&["MGET", "kept", "\0reserved"]).await.error().contains("reserved"), "{}", context);
        assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(1), "{}", context);

        // One write: after a restart either all keys of an MSET are there
        // or none. Here, that many keys arrive together at all.
        let pairs: Vec<String> = (0..500).flat_map(|i| [format!("key{}", i), format!("value{}", i)]).collect();
        assert_eq!(c.call(&with(&["MSET"], &pairs)).await, ok(), "{}", context);
        assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(501), "{}", context);
        assert_eq!(c.call(&["MGET", "key0", "key499"]).await, bulks(&["value0", "value499"]), "{}", context);
        checked(&server, &context);
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn dbsize_counts_keys_exactly() {
    for (kind, format) in kinds_and_formats() {
        let context = format!("{:?} format {}", kind, format);
        let server = start(kind, format).await;
        let mut c = server.connect().await;
        assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(0), "{}: an empty database", context);
        assert_eq!(c.line("DBSIZE").await, "0", "{}", context);

        // One key of every type, the empty key, and collections stored per
        // element, whose elements are not keys.
        assert_eq!(c.call(&["SET", "string", "v"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["SET", "", "the empty key"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["RPUSH", "list", "a", "b"]).await, Value::Int(2), "{}", context);
        assert_eq!(c.call(&["SADD", "set", "a"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["HSET", "hash", "f", "v"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["ZADD", "zset", "1", "a"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["JSON.SET", "json", "$", "{}"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["XADD", "stream", "1-1", "f", "v"]).await, bulk("1-1"), "{}", context);
        let members: Vec<String> = (0..300).map(|i| format!("m{}", i)).collect();
        assert_eq!(c.call(&with(&["SADD", "bigset"], &members)).await, Value::Int(300), "{}", context);
        assert_eq!(c.call(&with(&["RPUSH", "biglist"], &members)).await, Value::Int(300), "{}", context);
        let scored: Vec<String> = (0..300).flat_map(|i| [i.to_string(), format!("m{}", i)]).collect();
        assert_eq!(c.call(&with(&["ZADD", "bigzset"], &scored)).await, Value::Int(300), "{}", context);
        assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(11), "{}", context);
        assert_eq!(c.line("DBSIZE").await, "11", "{}", context);
        if let Some(report) = checked(&server, &context) {
            assert_eq!(report.headers, 11, "{}: DBSIZE is the number of headers", context);
            assert_eq!(report.per_element_collections, 3, "{}", context);
        }

        // Keys that sort around the reserved namespace.
        assert_eq!(c.call(&["SET", "\u{1}low", "v"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["SET", "\u{10FFFF}high", "v"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(13), "{}", context);

        // Removing keys, one whole and one by its last element.
        assert_eq!(c.call(&["DEL", "bigset", "string", "missing"]).await, Value::Int(2), "{}", context);
        assert_eq!(c.call(&["SREM", "set", "a"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(10), "{}", context);
        // Overwriting counts once.
        assert_eq!(c.call(&["SET", "list", "now a string"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(10), "{}", context);
        assert!(matches!(c.call(&["DBSIZE", "extra"]).await, Value::Error(_)), "{}", context);
        checked(&server, &context);
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn strlen_and_setnx() {
    for (kind, format) in kinds_and_formats() {
        let context = format!("{:?} format {}", kind, format);
        let server = start(kind, format).await;
        let mut c = server.connect().await;

        assert_eq!(c.call(&["STRLEN", "missing"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["SET", "s", "héllo"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["STRLEN", "s"]).await, Value::Int(6), "{}: bytes, not characters", context);
        assert_eq!(c.call(&["SET", "empty", ""]).await, ok(), "{}", context);
        assert_eq!(c.call(&["STRLEN", "empty"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["RPUSH", "list", "item"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["STRLEN", "list"]).await.error(), WRONGTYPE, "{}", context);
        assert_eq!(c.line("STRLEN s").await, "6", "{}", context);
        assert!(matches!(c.call(&["STRLEN"]).await, Value::Error(_)), "{}", context);
        assert!(matches!(c.call(&["STRLEN", "s", "t"]).await, Value::Error(_)), "{}", context);

        assert_eq!(c.call(&["SETNX", "n", "first"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["SETNX", "n", "second"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["GET", "n"]).await, bulk("first"), "{}", context);
        // A key of any type exists.
        assert_eq!(c.call(&["SETNX", "list", "v"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["TYPE", "list"]).await, Value::Simple("list".to_string()), "{}", context);
        assert_eq!(c.call(&["SETNX", "spaced", "two  words"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["GET", "spaced"]).await, bulk("two  words"), "{}", context);
        assert_eq!(c.line("SETNX ln value").await, "1", "{}", context);
        assert_eq!(c.line("SETNX ln other").await, "0", "{}", context);
        assert_eq!(c.line("GET ln").await, "value", "{}", context);
        assert!(matches!(c.call(&["SETNX", "n"]).await, Value::Error(_)), "{}", context);
        assert!(matches!(c.call(&["SETNX", "n", "v", "extra"]).await, Value::Error(_)), "{}", context);
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn set_takes_nx_xx_get_and_the_expiry_options() {
    for (kind, format) in kinds_and_formats() {
        let context = format!("{:?} format {}", kind, format);
        let server = start(kind, format).await;
        let mut c = server.connect().await;

        // NX: only if the key does not exist.
        assert_eq!(c.call(&["SET", "k", "1", "NX"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["SET", "k", "2", "NX"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["GET", "k"]).await, bulk("1"), "{}", context);
        // XX: only if it does.
        assert_eq!(c.call(&["SET", "absent", "1", "XX"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["EXISTS", "absent"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["SET", "k", "3", "xx"]).await, ok(), "{}: options in any case", context);
        assert_eq!(c.call(&["GET", "k"]).await, bulk("3"), "{}", context);
        // GET: the old value, or nil; the new one is set either way.
        assert_eq!(c.call(&["SET", "k", "4", "GET"]).await, bulk("3"), "{}", context);
        assert_eq!(c.call(&["SET", "fresh", "1", "GET"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["MGET", "k", "fresh"]).await, bulks(&["4", "1"]), "{}", context);
        // Together: the old value whether or not the condition let it be set.
        assert_eq!(c.call(&["SET", "k", "5", "NX", "GET"]).await, bulk("4"), "{}", context);
        assert_eq!(c.call(&["GET", "k"]).await, bulk("4"), "{}", context);
        assert_eq!(c.call(&["SET", "k", "6", "GET", "XX"]).await, bulk("4"), "{}", context);
        assert_eq!(c.call(&["GET", "k"]).await, bulk("6"), "{}", context);
        assert_eq!(c.call(&["SET", "newer", "1", "GET", "NX"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["GET", "newer"]).await, bulk("1"), "{}", context);
        assert_eq!(c.call(&["SET", "nothing", "1", "XX", "GET"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["EXISTS", "nothing"]).await, Value::Int(0), "{}", context);

        // GET of a key that holds another type: refused, nothing changes.
        assert_eq!(c.call(&["RPUSH", "list", "item"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["SET", "list", "v", "GET"]).await.error(), WRONGTYPE, "{}", context);
        assert_eq!(c.call(&["TYPE", "list"]).await, Value::Simple("list".to_string()), "{}", context);
        // Without GET, XX replaces a value of any type, a large one too.
        let members: Vec<String> = (0..300).map(|i| format!("m{}", i)).collect();
        assert_eq!(c.call(&with(&["SADD", "set"], &members)).await, Value::Int(300), "{}", context);
        assert_eq!(c.call(&["SET", "set", "v", "NX"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["SCARD", "set"]).await, Value::Int(300), "{}", context);
        assert_eq!(c.call(&["SET", "set", "v", "XX"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["GET", "set"]).await, bulk("v"), "{}", context);
        if let Some(report) = checked(&server, &context) {
            assert_eq!((report.per_element_collections, report.elements), (0, 0), "{}", context);
        }

        // The options that give the key a time to live: taken by a
        // format-2 database, and refused by a format-1 database, which has
        // nowhere to store the time. Saying so beats setting a key that
        // never expires.
        for (index, args) in [
            &["SET", "e", "v", "EX", "10"][..],
            &["SET", "e", "v", "PX", "10000"],
            &["SET", "e", "v", "EXAT", "1900000000"],
            &["SET", "e", "v", "PXAT", "1900000000000"],
            &["SET", "e", "v", "ex", "10"],
            &["SET", "e", "v", "NX", "EX", "10"],
        ]
        .into_iter()
        .enumerate()
        {
            let reply = c.call(args).await;
            if format == 1 {
                let message = reply.error();
                assert!(
                    message.starts_with("ERR SET WITH ") && message.contains("key expiry needs storage format 2"),
                    "{}: {:?}: {}",
                    context,
                    args,
                    message
                );
                assert_eq!(c.call(&["TTL", "e"]).await, Value::Int(-2), "{}: {:?}", context, args);
            } else {
                assert_eq!(reply, ok(), "{}: {:?}", context, args);
                let ttl = c.call(&["TTL", "e"]).await.int();
                let most = if index >= 2 && index < 4 { i64::MAX } else { 10 };
                assert!(ttl >= 9 && ttl <= most, "{}: {:?}: TTL {}", context, args, ttl);
                assert_eq!(c.call(&["DEL", "e"]).await, Value::Int(1), "{}", context);
            }
        }
        // KEEPTTL stores no time of its own, so every database takes it.
        assert_eq!(c.call(&["SET", "e", "v", "KEEPTTL"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["TTL", "e"]).await, Value::Int(-1), "{}", context);
        assert_eq!(c.call(&["DEL", "e"]).await, Value::Int(1), "{}", context);
        assert_eq!(c.call(&["EXISTS", "e"]).await, Value::Int(0), "{}: nothing was set", context);
        // Not options at all.
        for args in [&["SET", "e", "v", "NX", "XX"][..], &["SET", "e", "v", "BOGUS"], &["SET", "e", "v", "10"], &["SET", "e", "v", ""]] {
            assert_eq!(c.call(args).await.error(), "ERR syntax error", "{}: {:?}", context, args);
        }
        assert_eq!(c.call(&["EXISTS", "e"]).await, Value::Int(0), "{}", context);
        assert_eq!(c.call(&["SET", "e", "v", "NX", "nx"]).await, ok(), "{}: an option twice is that option", context);

        // A line has no options: all that follows the key is the value.
        // The C parser takes a value of one token only, and refuses the
        // line. Either way `NX` is never an option there.
        if cfg!(feature = "c_parser") {
            assert!(c.line("SET lk v NX").await.starts_with("ERROR: "), "{}", context);
            assert_eq!(c.call(&["EXISTS", "lk"]).await, Value::Int(0), "{}", context);
        } else {
            assert_eq!(c.line("SET lk v NX").await, "OK", "{}", context);
            assert_eq!(c.line("SET lk w NX").await, "OK", "{}", context);
            assert_eq!(c.call(&["GET", "lk"]).await, bulk("w NX"), "{}", context);
        }
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_pop_with_a_count_on_a_missing_key_is_a_nil_array() {
    for (kind, format) in kinds_and_formats() {
        let context = format!("{:?} format {}", kind, format);
        let server = start(kind, format).await;
        let mut c = server.connect().await;

        for command in ["LPOP", "RPOP"] {
            assert_eq!(c.call(&[command, "missing", "3"]).await, Value::NilArray, "{} {}", context, command);
            assert_eq!(c.call(&[command, "missing", "0"]).await, Value::NilArray, "{} {}", context, command);
            assert_eq!(c.wire(&resp(&[command, "missing", "2"]), "*-1\r\n").await, "*-1\r\n", "{} {}", context, command);
            // Without a count the reply is one item, and so a nil string.
            assert_eq!(c.call(&[command, "missing"]).await, Value::Nil, "{} {}", context, command);
            assert_eq!(c.wire(&resp(&[command, "missing"]), "$-1\r\n").await, "$-1\r\n", "{} {}", context, command);
            assert_eq!(c.line(&format!("{} missing 2", command)).await, "(nil)", "{} {}", context, command);
        }
        assert_eq!(c.call(&["RPUSH", "l", "a", "b", "c"]).await, Value::Int(3), "{}", context);
        assert_eq!(c.call(&["LPOP", "l", "2"]).await, bulks(&["a", "b"]), "{}", context);
        assert_eq!(c.call(&["RPOP", "l", "0"]).await, Value::Array(vec![]), "{}: the key exists", context);
        assert_eq!(c.call(&["RPOP", "l", "5"]).await, bulks(&["c"]), "{}", context);
        // The list is gone with its last item.
        assert_eq!(c.call(&["LPOP", "l", "1"]).await, Value::NilArray, "{}", context);
        assert_eq!(c.call(&["SET", "text", "v"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["LPOP", "text", "1"]).await.error(), WRONGTYPE, "{}", context);
        drop(c);
        server.shut_down().await;
    }
}

#[tokio::test]
async fn the_new_commands_need_the_password() {
    for kind in KINDS {
        let server = start_with(kind, 2, Some("s3cret-password"), |_| {}).await;
        let mut c = server.connect_silently().await;
        for args in [
            &["MSET", "a", "1"][..],
            &["MGET", "a"],
            &["HSET", "h", "a", "1", "b", "2"],
            &["HMGET", "h", "a"],
            &["HLEN", "h"],
            &["STRLEN", "a"],
            &["SETNX", "a", "1"],
            &["SET", "a", "1", "NX"],
            &["DBSIZE"],
            &["INFO"],
            &["INFO", "server"],
            &["SLOWLOG", "GET"],
            &["SLOWLOG", "RESET"],
            // What does not parse says no more than what does.
            &["SET", "a", "1", "EX", "10"],
            &["MSET", "a"],
        ] {
            assert_eq!(c.call(args).await.error(), NOAUTH, "{:?}: {:?}", kind, args);
        }
        assert_eq!(c.line("DBSIZE").await, format!("ERROR: {}", NOAUTH), "{:?}", kind);
        assert_eq!(c.call(&["AUTH", "s3cret-password"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["DBSIZE"]).await, Value::Int(0), "{:?}: nothing was executed before AUTH", kind);
        drop(c);
        server.shut_down().await;
    }
}

/// Both parsers give the same requests for the same lines. With the
/// `c_parser` feature `Request::parse` is the C parser for most commands.
#[test]
fn the_line_parsers_agree_on_the_new_commands() {
    let lines = [
        "HSET h a 1",
        "HSET h a 1 b 2",
        "hset h a 1 b 2 c 3",
        "HMGET h a b",
        "HLEN h",
        "MGET a b c",
        "MSET a 1 b 2",
        "STRLEN a",
        "SETNX a value",
        "DBSIZE",
        "dbsize",
        "INFO",
        "INFO stats",
        "info Commandstats",
        "SLOWLOG GET",
        "SLOWLOG GET 5",
        "slowlog get -1",
        "SLOWLOG LEN",
        "SLOWLOG RESET",
        "XRANGE s - + COUNT 2",
        "LPOP l 2",
    ];
    for line in lines {
        let parsed = Request::parse(line).unwrap_or_else(|e| panic!("{:?} does not parse: {}", line, e));
        let by_rust = Request::parse_rust(line).unwrap_or_else(|e| panic!("{:?} does not parse in Rust: {}", line, e));
        assert_eq!(format!("{:?}", parsed), format!("{:?}", by_rust), "{:?}", line);
    }
    let refused = [
        "HSET h",
        "HSET h a",
        "HSET h a 1 b",
        "HMGET h",
        "HLEN",
        "HLEN h x",
        "MGET",
        "MSET",
        "MSET a",
        "MSET a 1 b",
        "STRLEN",
        "SETNX a",
        "DBSIZE now",
        "INFO a b",
        "SLOWLOG",
        "SLOWLOG GET x",
        "SLOWLOG GET 1 2",
        "SLOWLOG LEN 1",
        "SLOWLOG PURGE",
    ];
    for line in refused {
        assert!(Request::parse(line).is_err(), "{:?} was accepted", line);
        assert!(Request::parse_rust(line).is_err(), "{:?} was accepted by the Rust parser", line);
    }

    // What the requests are.
    let debug = |line: &str| format!("{:?}", Request::parse(line).unwrap());
    assert_eq!(debug("HSET h a 1"), format!("{:?}", Request::HSet { key: "h".into(), field: "a".into(), value: "1".into() }));
    assert_eq!(
        debug("HSET h a 1 b 2"),
        format!("{:?}", Request::HSetMany { key: "h".into(), pairs: vec![("a".into(), "1".into()), ("b".into(), "2".into())] })
    );
    assert_eq!(debug("INFO stats"), format!("{:?}", Request::InfoSection { section: "stats".into() }));
    assert_eq!(debug("SLOWLOG GET 5"), format!("{:?}", Request::Slowlog { action: SlowlogAction::Get { count: Some(5) } }));
    assert_eq!(debug("SLOWLOG GET"), format!("{:?}", Request::Slowlog { action: SlowlogAction::Get { count: Some(10) } }));
    assert_eq!(debug("SLOWLOG get -1"), format!("{:?}", Request::Slowlog { action: SlowlogAction::Get { count: None } }));
    // A line's XRANGE is the flat one; a RESP request's the nested one.
    assert!(matches!(Request::parse("XRANGE s - +").unwrap(), Request::XRange { .. }));
    let args = |args: &[&str]| args.iter().map(|arg| arg.as_bytes().to_vec()).collect::<Vec<_>>();
    assert!(matches!(Request::from_resp_args(args(&["XRANGE", "s", "-", "+"])).unwrap(), Request::XRangeEntries { .. }));
    // Options of SET exist over RESP only.
    assert!(matches!(Request::parse_rust("SET k v NX").unwrap(), Request::Set { value, .. } if value == "v NX"));
    if cfg!(feature = "c_parser") {
        assert!(Request::parse("SET k v NX").is_err(), "the C parser takes a value of one token");
    }
    match Request::from_resp_args(args(&["SET", "k", "v", "nx", "GET"])).unwrap() {
        Request::SetWith { condition, get, value, .. } => {
            assert_eq!((condition, get, value.as_str()), (Some(SetCondition::IfAbsent), true, "v"));
        }
        other => panic!("{:?}", other),
    }
    assert!(matches!(Request::from_resp_args(args(&["SET", "k", "v"])).unwrap(), Request::Set { .. }));
}

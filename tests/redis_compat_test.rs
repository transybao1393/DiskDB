//! Places where DiskDB follows the rule Redis has, checked against a real
//! Redis 8 when these were written: what an integer is, which scores
//! `ZADD` takes, `-0` as a score, and `LPOP`/`RPOP` with a count.
//!
//! Every case runs on format 1, on format 2 inline and on format 2 with
//! one record per element. Command lines use single-token values, so they
//! mean the same with the Rust parser and with the `c_parser` feature.

use diskdb::config::SyncMode;
use diskdb::data_types::DataType;
use diskdb::protocol::{parse_integer, parse_score, Request, Response};
use diskdb::storage::rocksdb_storage::StorageOptions;
use diskdb::{Database, DiskDBError};
use std::collections::BTreeMap;
use tempfile::TempDir;

/// Format 1, format 2 inline, and format 2 with one record per element.
const LAYOUTS: [(u32, usize); 3] = [(1, 128), (2, 128), (2, 1)];

fn open(format: u32, inline_max_entries: usize) -> (TempDir, Database) {
    let dir = TempDir::new().unwrap();
    let options =
        StorageOptions { new_database_format: format, inline_max_entries, sync_mode: SyncMode::No, ..StorageOptions::default() };
    let db = Database::open_with_options(dir.path().join("db"), &options).unwrap();
    (dir, db)
}

fn string(value: &str) -> Response {
    Response::String(Some(value.to_string()))
}

fn strings(values: &[&str]) -> Response {
    Response::Array(values.iter().map(|value| string(value)).collect())
}

fn is_nil(reply: &Response) -> bool {
    matches!(reply, Response::Null | Response::String(None))
}

/// The error a command is refused with, whichever kind it is.
async fn refusal(db: &Database, line: &str) -> String {
    match db.execute_str(line).await {
        Err(DiskDBError::Command(message)) | Err(DiskDBError::Protocol(message)) => message,
        other => panic!("{:?} should be refused, got {:?}", line, other),
    }
}

fn resp(args: &[&str]) -> diskdb::Result<Request> {
    Request::from_resp_args(args.iter().map(|arg| arg.as_bytes().to_vec()).collect())
}

// ---------------------------------------------------------------------------
// Integers
// ---------------------------------------------------------------------------

#[test]
fn an_integer_is_what_redis_takes_for_one() {
    for (text, expected) in [
        ("0", Some(0)),
        ("7", Some(7)),
        ("-7", Some(-7)),
        ("10", Some(10)),
        ("9223372036854775807", Some(i64::MAX)),
        ("-9223372036854775808", Some(i64::MIN)),
        ("9223372036854775808", None),
        ("-9223372036854775809", None),
        ("99999999999999999999999", None),
        ("+12", None),
        ("012", None),
        ("00", None),
        ("-0", None),
        ("-01", None),
        ("", None),
        ("-", None),
        ("+", None),
        (" 1", None),
        ("1 ", None),
        ("1.0", None),
        ("1e3", None),
        ("0x10", None),
        ("١", None),
        ("--1", None),
    ] {
        assert_eq!(parse_integer(text), expected, "{:?}", text);
    }
}

#[tokio::test]
async fn a_counter_that_is_not_an_integer_by_the_redis_rule_is_refused_and_kept() {
    for (format, inline_max_entries) in LAYOUTS {
        let (_dir, db) = open(format, inline_max_entries);
        for stored in ["+12", "012", "-0", " 1", "1 ", "", "-", "1.0", "9223372036854775808"] {
            db.set("ns", stored).await.unwrap();
            for request in [
                Request::Incr { key: "ns".into() },
                Request::Decr { key: "ns".into() },
                Request::IncrBy { key: "ns".into(), delta: 5 },
                Request::DecrBy { key: "ns".into(), delta: 5 },
            ] {
                match db.execute(request.clone()).await {
                    Err(DiskDBError::Command(message)) => {
                        assert!(message.contains("not an integer"), "format {} {:?}: {}", format, stored, message)
                    }
                    other => panic!("format {}: {:?} on {:?} gave {:?}", format, request, stored, other),
                }
            }
            // The stored text is not rewritten.
            assert_eq!(db.get("ns").await.unwrap().as_deref(), Some(stored), "format {}", format);
        }
        for (stored, after_incr) in [("0", 1), ("-5", -4), ("12", 13), ("-9223372036854775808", i64::MIN + 1)] {
            db.set("ns", stored).await.unwrap();
            assert_eq!(db.incr("ns").await.unwrap(), after_incr, "format {} {:?}", format, stored);
        }
        db.set("ns", "9223372036854775807").await.unwrap();
        assert!(db.incr("ns").await.is_err());
        assert_eq!(db.get("ns").await.unwrap().as_deref(), Some("9223372036854775807"));
    }
}

#[tokio::test]
async fn integer_arguments_follow_the_redis_rule() {
    for (format, inline_max_entries) in LAYOUTS {
        let (_dir, db) = open(format, inline_max_entries);
        db.execute_str("RPUSH l a b c d e").await.unwrap();
        db.execute_str("ZADD z 1 a 2 b").await.unwrap();
        db.execute_str("XADD s 1-1 f v").await.unwrap();
        db.execute_str("HSET h a 1").await.unwrap();

        for refused in [
            "INCRBY n +1",
            "INCRBY n 01",
            "INCRBY n -0",
            "INCRBY n 1.0",
            "INCRBY n 9223372036854775808",
            "DECRBY n +1",
            "DECRBY n 00",
            "LRANGE l +0 -1",
            "LRANGE l 00 -1",
            "LRANGE l 0 -01",
            "LRANGE l -0 1",
            "ZRANGE z +0 -1",
            "ZRANGE z 00 1",
            "ZRANGE z 0 -0",
            "XRANGE s - + COUNT +1",
            "XRANGE s - + COUNT 01",
            "XRANGE s - + COUNT x",
            "HSCAN h 0 COUNT +5",
            "HSCAN h 0 COUNT 05",
            "HSCAN h 0 COUNT -1",
            "SELECT +0",
            "SELECT 00",
            "HELLO +2",
            "HELLO 02",
        ] {
            let message = refusal(&db, refused).await;
            assert!(!message.is_empty(), "format {}: {}", format, refused);
        }
        // Nothing was created or changed by a refused command.
        assert_eq!(db.get("n").await.unwrap(), None, "format {}", format);

        // The same arguments in canonical form are taken.
        assert_eq!(db.execute_str("INCRBY n 1").await.unwrap(), Response::Integer(1));
        assert_eq!(db.execute_str("INCRBY n -3").await.unwrap(), Response::Integer(-2));
        assert_eq!(db.execute_str("DECRBY n -9223372036854775807").await.unwrap(), Response::Integer(i64::MAX - 2));
        assert_eq!(db.execute_str("LRANGE l 0 -1").await.unwrap(), strings(&["a", "b", "c", "d", "e"]));
        assert_eq!(db.execute_str("LRANGE l -2 10").await.unwrap(), strings(&["d", "e"]));
        assert_eq!(db.execute_str("ZRANGE z 0 0").await.unwrap(), strings(&["a"]));
        assert_eq!(db.execute_str("XRANGE s - + COUNT 1").await.unwrap(), strings(&["1-1", "f", "v"]));
        assert_eq!(db.execute_str("HSCAN h 0 COUNT 5").await.unwrap(), Response::Array(vec![string("0"), strings(&["a", "1"])]));
        assert_eq!(db.execute_str("SELECT 0").await.unwrap(), Response::Ok);
        // As in Redis, a count of 0 or below returns nothing.
        for line in ["XRANGE s - + COUNT 0", "XRANGE s - + COUNT -1", "XRANGE s - + COUNT -9223372036854775808"] {
            assert_eq!(db.execute_str(line).await.unwrap(), strings(&[]), "format {}: {}", format, line);
        }

        // RESP arguments take the same path.
        assert!(resp(&["INCRBY", "n", "+1"]).is_err());
        assert!(resp(&["INCRBY", "n", " 1"]).is_err());
        assert!(resp(&["LRANGE", "l", "0", "-1 "]).is_err());
        assert!(resp(&["INCRBY", "n", "1"]).is_ok());
    }
}

// ---------------------------------------------------------------------------
// Scores
// ---------------------------------------------------------------------------

#[test]
fn a_score_is_a_number_a_double_can_hold() {
    let not_a_float = |text: &str| match parse_score(text) {
        Err(DiskDBError::Command(message)) => assert_eq!(message, "ERR value is not a valid float", "{:?}", text),
        other => panic!("{:?}: {:?}", text, other),
    };
    for text in ["1e400", "-1e400", "1.8e308", "1e-400", "-1e-400", "0.0001e-400", "nan", "NaN", "-nan"] {
        not_a_float(text);
    }
    for (text, expected) in [
        ("inf", f64::INFINITY),
        ("+inf", f64::INFINITY),
        ("-inf", f64::NEG_INFINITY),
        ("infinity", f64::INFINITY),
        ("-Infinity", f64::NEG_INFINITY),
        ("+INFINITY", f64::INFINITY),
        ("INF", f64::INFINITY),
        ("1.7976931348623157e308", f64::MAX),
        ("-1.7976931348623157e308", f64::MIN),
        ("4.9e-324", 5e-324),
        ("0", 0.0),
        ("0e5", 0.0),
        ("0.000", 0.0),
        ("0e-400", 0.0),
        ("1e3", 1000.0),
        (".5", 0.5),
        ("5.", 5.0),
        ("+5", 5.0),
    ] {
        assert_eq!(parse_score(text).unwrap(), Some(expected), "{:?}", text);
    }
    assert!(parse_score("-0").unwrap().is_some_and(|score| score == 0.0));
    for text in ["", "abc", "1_0", "infinit", " 1", "1 ", "1e", "--1"] {
        assert_eq!(parse_score(text).unwrap(), None, "{:?}", text);
    }
}

#[tokio::test]
async fn zadd_refuses_a_score_that_overflows_and_takes_a_literal_infinity() {
    for (format, inline_max_entries) in LAYOUTS {
        let (_dir, db) = open(format, inline_max_entries);
        for refused in ["ZADD zf 1e400 m", "ZADD zf -1e400 m", "ZADD zf 1.8e308 m", "ZADD zf 1e-400 m", "ZADD zf 1 ok 1e999 m"] {
            assert_eq!(refusal(&db, refused).await, "ERR value is not a valid float", "format {}: {}", format, refused);
        }
        assert_eq!(db.execute_str("EXISTS zf").await.unwrap(), Response::Integer(0), "format {}", format);
        assert!(resp(&["ZADD", "zf", "1e400", "m"]).is_err());

        assert_eq!(
            db.execute_str("ZADD zf inf a +inf b -inf c infinity d -Infinity e +Infinity f INF g").await.unwrap(),
            Response::Integer(7)
        );
        assert_eq!(
            db.execute_str("ZRANGE zf 0 -1 WITHSCORES").await.unwrap(),
            strings(&["c", "-inf", "e", "-inf", "a", "inf", "b", "inf", "d", "inf", "f", "inf", "g", "inf"]),
            "format {}",
            format
        );
    }
}

#[tokio::test]
async fn a_score_of_minus_zero_is_zero() {
    for (format, inline_max_entries) in LAYOUTS {
        let (_dir, db) = open(format, inline_max_entries);
        assert_eq!(db.execute_str("ZADD zz -0 b 0 a").await.unwrap(), Response::Integer(2));
        assert_eq!(db.execute_str("ZADD zz -0.0 c").await.unwrap(), Response::Integer(1));
        // Equal scores: the members are in member order, and no sign is
        // printed.
        assert_eq!(
            db.execute_str("ZRANGE zz 0 -1 WITHSCORES").await.unwrap(),
            strings(&["a", "0", "b", "0", "c", "0"]),
            "format {}",
            format
        );
        assert_eq!(db.execute_str("ZSCORE zz b").await.unwrap(), string("0"));
        // The typed method and a request built by hand are normalised too.
        assert!(db.zadd("zz", -0.0, "d").await.unwrap());
        assert!(db.zscore("zz", "d").await.unwrap().is_some_and(|score| score == 0.0 && score.is_sign_positive()));
        db.execute(Request::ZAdd { key: "zz".into(), members: vec![(-0.0, "e".into())] }).await.unwrap();
        assert_eq!(db.execute_str("ZSCORE zz e").await.unwrap(), string("0"));
        assert_eq!(db.execute_str("ZSCAN zz 0").await.unwrap(), Response::Array(vec![
            string("0"),
            strings(&["a", "0", "b", "0", "c", "0", "d", "0", "e", "0"]),
        ]));

        // A sorted set stored with `-0` before this rule still reads, as it
        // was stored; writing the member again makes it `0`.
        let old: BTreeMap<String, f64> = [("neg".to_string(), -0.0), ("pos".to_string(), 0.0)].into_iter().collect();
        db.storage().set("old", DataType::SortedSet(old)).await.unwrap();
        assert_eq!(db.execute_str("ZSCORE old neg").await.unwrap(), string("-0"), "format {}", format);
        assert_eq!(db.execute_str("ZCARD old").await.unwrap(), Response::Integer(2));
        let Response::Array(items) = db.execute_str("ZRANGE old 0 -1 WITHSCORES").await.unwrap() else { panic!("not an array") };
        assert_eq!(items.len(), 4, "format {}", format);
        assert_eq!(db.execute_str("ZADD old -0 neg").await.unwrap(), Response::Integer(0));
        assert_eq!(db.execute_str("ZSCORE old neg").await.unwrap(), string("0"), "format {}", format);
        assert_eq!(db.execute_str("ZRANGE old 0 -1 WITHSCORES").await.unwrap(), strings(&["neg", "0", "pos", "0"]));
    }
}

// ---------------------------------------------------------------------------
// LPOP and RPOP with a count
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lpop_and_rpop_take_a_count() {
    for (format, inline_max_entries) in LAYOUTS {
        let what = format!("format {} with at most {} inline entries", format, inline_max_entries);
        let (_dir, db) = open(format, inline_max_entries);
        db.execute_str("RPUSH l a b c d e f g h").await.unwrap();

        assert_eq!(db.execute_str("LPOP l 2").await.unwrap(), strings(&["a", "b"]), "{}", what);
        // From the tail, the last item first.
        assert_eq!(db.execute_str("RPOP l 2").await.unwrap(), strings(&["h", "g"]), "{}", what);
        assert_eq!(db.execute_str("LRANGE l 0 -1").await.unwrap(), strings(&["c", "d", "e", "f"]), "{}", what);
        // A count of 0 pops nothing: an empty array for a list, nil for no key.
        assert_eq!(db.execute_str("LPOP l 0").await.unwrap(), strings(&[]), "{}", what);
        assert_eq!(db.execute_str("RPOP l 0").await.unwrap(), strings(&[]), "{}", what);
        assert_eq!(db.execute_str("LLEN l").await.unwrap(), Response::Integer(4), "{}", what);
        for line in ["LPOP nokey 2", "LPOP nokey 0", "RPOP nokey 2", "RPOP nokey 0"] {
            assert!(is_nil(&db.execute_str(line).await.unwrap()), "{}: {}", what, line);
        }
        assert_eq!(db.execute_str("LPOP l 1").await.unwrap(), strings(&["c"]), "{}", what);
        // Without a count the reply is the item itself, as before.
        assert_eq!(db.execute_str("LPOP l").await.unwrap(), string("d"), "{}", what);
        assert_eq!(db.execute_str("RPOP l").await.unwrap(), string("f"), "{}", what);
        // More than there is: everything, and the key is gone.
        assert_eq!(db.execute_str("RPOP l 10").await.unwrap(), strings(&["e"]), "{}", what);
        assert_eq!(db.execute_str("EXISTS l").await.unwrap(), Response::Integer(0), "{}", what);
        assert!(is_nil(&db.execute_str("LPOP l 10").await.unwrap()), "{}", what);
        assert!(is_nil(&db.execute_str("LPOP l").await.unwrap()), "{}", what);

        // A count that is not a non-negative integer, checked before the key.
        db.set("text", "x").await.unwrap();
        db.execute_str("RPUSH m a b c").await.unwrap();
        for refused in [
            "LPOP m -1", "LPOP m +1", "LPOP m 01", "LPOP m abc", "LPOP m 1.5", "LPOP m 99999999999999999999", "RPOP m -1",
            "LPOP nokey -1", "LPOP text -1", "RPOP text abc",
        ] {
            assert_eq!(refusal(&db, refused).await, "ERR value is out of range, must be positive", "{}: {}", what, refused);
        }
        assert!(db.execute_str("LPOP m 1 2").await.is_err(), "{}", what);
        assert!(refusal(&db, "LPOP text 1").await.starts_with("WRONGTYPE"), "{}", what);
        assert!(refusal(&db, "RPOP text 0").await.starts_with("WRONGTYPE"), "{}", what);
        assert_eq!(db.execute_str("LRANGE m 0 -1").await.unwrap(), strings(&["a", "b", "c"]), "{}", what);
        assert_eq!(db.execute_str("LPOP m 9223372036854775807").await.unwrap(), strings(&["a", "b", "c"]), "{}", what);
        assert_eq!(db.execute_str("EXISTS m").await.unwrap(), Response::Integer(0), "{}", what);

        // RESP arguments and the typed methods.
        db.rpush("t", &["1", "2", "3", "4", "5", "6"]).await.unwrap();
        assert_eq!(db.execute(resp(&["LPOP", "t", "2"]).unwrap()).await.unwrap(), strings(&["1", "2"]), "{}", what);
        assert!(resp(&["LPOP", "t", "-2"]).is_err());
        assert_eq!(db.lpop_count("t", 1).await.unwrap(), Some(vec!["3".to_string()]), "{}", what);
        assert_eq!(db.rpop_count("t", 2).await.unwrap(), Some(vec!["6".to_string(), "5".to_string()]), "{}", what);
        assert_eq!(db.lpop_count("t", 0).await.unwrap(), Some(vec![]), "{}", what);
        assert_eq!(db.rpop_count("t", 5).await.unwrap(), Some(vec!["4".to_string()]), "{}", what);
        assert_eq!(db.lpop_count("t", 5).await.unwrap(), None, "{}", what);
        assert_eq!(db.rpop_count("nokey", 0).await.unwrap(), None, "{}", what);
        assert_eq!(db.lpop("t").await.unwrap(), None, "{}", what);

        // A long list, popped from both ends in steps, comes out in order.
        let items: Vec<String> = (0..500).map(|n| format!("item{}", n)).collect();
        let refs: Vec<&str> = items.iter().map(String::as_str).collect();
        db.rpush("big", &refs).await.unwrap();
        let mut head = Vec::new();
        let mut tail = Vec::new();
        loop {
            let Some(popped) = db.lpop_count("big", 37).await.unwrap() else { break };
            head.extend(popped);
            let Some(popped) = db.rpop_count("big", 11).await.unwrap() else { break };
            tail.extend(popped);
        }
        tail.reverse();
        head.extend(tail);
        assert_eq!(head, items, "{}", what);
        assert_eq!(db.execute_str("EXISTS big").await.unwrap(), Response::Integer(0), "{}", what);
    }
}

/// The text of a request with a count reads back as the same request.
#[test]
fn a_pop_with_a_count_prints_its_count() {
    let request = Request::parse("LPOP l 3").unwrap();
    assert!(matches!(&request, Request::LPop { key, count: Some(3) } if key == "l"));
    assert_eq!(request.to_string(), "LPOP l 3");
    assert_eq!(Request::parse("RPOP l").unwrap().to_string(), "RPOP l");
    assert!(matches!(Request::parse("rpop l 0").unwrap(), Request::RPop { count: Some(0), .. }));
}

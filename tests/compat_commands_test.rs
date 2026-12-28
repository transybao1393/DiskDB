//! The commands added to close gaps with Redis: `HINCRBY`, `HKEYS`,
//! `HVALS`, `ZINCRBY`, `ZRANGEBYSCORE`, `ZREVRANGEBYSCORE`, `ZREVRANGE`
//! (and `ZRANGE ... REV`), `ZCOUNT`, `ZRANK`, `LTRIM`, `LINDEX`, `UNLINK`,
//! `GETRANGE` and `XREVRANGE`.
//!
//! Every test runs on both servers and, unless it needs expiry or a
//! transaction, on both storage formats. The replies expected here are the
//! ones Redis gives; where DiskDB differs on purpose the test says so.
//! `tests/differential_test.rs` holds the two storage formats together on
//! random commands, and `tests/transaction_test.rs` a transaction together
//! with the same commands run alone.

mod common;

use common::wire::{bulk, bulks, kinds_and_formats, ok, start, start_with, Client, Value, KINDS};
use std::time::Duration;

fn int(value: i64) -> Value {
    Value::Int(value)
}

fn error_of(reply: &Value) -> String {
    reply.error().to_string()
}

const WRONGTYPE: &str = "WRONGTYPE Operation against a key holding the wrong kind of value";

#[tokio::test]
async fn each_command_replies_as_redis_does() {
    for (kind, format) in kinds_and_formats() {
        let server = start(kind, format).await;
        let mut c = server.connect().await;
        let context = format!("{:?}, format {}", kind, format);

        // Lists.
        assert_eq!(c.call(&["RPUSH", "l", "a", "b", "c", "d", "e"]).await, int(5), "{}", context);
        assert_eq!(c.call(&["LINDEX", "l", "0"]).await, bulk("a"), "{}", context);
        assert_eq!(c.call(&["LINDEX", "l", "4"]).await, bulk("e"), "{}", context);
        assert_eq!(c.call(&["LINDEX", "l", "-1"]).await, bulk("e"), "{}", context);
        assert_eq!(c.call(&["LINDEX", "l", "-5"]).await, bulk("a"), "{}", context);
        assert_eq!(c.call(&["LINDEX", "l", "5"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["LINDEX", "l", "-6"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["LINDEX", "l", "9223372036854775807"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["LINDEX", "l", "-9223372036854775808"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["LINDEX", "nokey", "0"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["LTRIM", "l", "1", "3"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["LRANGE", "l", "0", "-1"]).await, bulks(&["b", "c", "d"]), "{}", context);
        assert_eq!(c.call(&["LTRIM", "l", "0", "-1"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["LTRIM", "l", "-100", "100"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["LRANGE", "l", "0", "-1"]).await, bulks(&["b", "c", "d"]), "{}", context);
        assert_eq!(c.call(&["LTRIM", "l", "-2", "-1"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["LRANGE", "l", "0", "-1"]).await, bulks(&["c", "d"]), "{}", context);
        // A list that keeps nothing is gone.
        assert_eq!(c.call(&["LTRIM", "l", "5", "9"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["EXISTS", "l"]).await, int(0), "{}", context);
        assert_eq!(c.call(&["TYPE", "l"]).await, Value::Simple("none".to_string()), "{}", context);
        assert_eq!(c.call(&["LTRIM", "nokey", "0", "1"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["EXISTS", "nokey"]).await, int(0), "{}", context);
        assert_eq!(c.call(&["RPUSH", "l", "x", "y"]).await, int(2), "{}", context);
        assert_eq!(c.call(&["LTRIM", "l", "1", "0"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["EXISTS", "l"]).await, int(0), "{}", context);

        // Strings.
        assert_eq!(c.call(&["SET", "s", "Hello World"]).await, ok(), "{}", context);
        for (start, end, expected) in [
            ("0", "4", "Hello"),
            ("-5", "-1", "World"),
            ("0", "-1", "Hello World"),
            ("6", "100", "World"),
            ("20", "30", ""),
            ("4", "2", ""),
            ("-1", "-5", ""),
            ("-100", "-99", "H"),
            ("-100", "2", "Hel"),
            ("10", "10", "d"),
            ("11", "11", ""),
            ("-9223372036854775808", "9223372036854775807", "Hello World"),
        ] {
            assert_eq!(c.call(&["GETRANGE", "s", start, end]).await, bulk(expected), "{} {} {}", context, start, end);
        }
        assert_eq!(c.call(&["GETRANGE", "nokey", "0", "-1"]).await, bulk(""), "{}", context);
        // Ranges count bytes. One that cuts a character in two is refused,
        // where Redis would send the bytes: a DiskDB reply is text.
        assert_eq!(c.call(&["SET", "u", "aéz"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["GETRANGE", "u", "0", "2"]).await, bulk("aé"), "{}", context);
        assert_eq!(c.call(&["GETRANGE", "u", "1", "2"]).await, bulk("é"), "{}", context);
        assert_eq!(c.call(&["GETRANGE", "u", "3", "3"]).await, bulk("z"), "{}", context);
        for (start, end) in [("0", "1"), ("2", "3"), ("1", "1")] {
            let reply = c.call(&["GETRANGE", "u", start, end]).await;
            assert!(error_of(&reply).starts_with("ERR the range begins or ends inside a multi-byte"), "{} {:?}", context, reply);
        }

        // Hashes.
        assert_eq!(c.call(&["HINCRBY", "h", "n", "5"]).await, int(5), "{}", context);
        assert_eq!(c.call(&["HINCRBY", "h", "n", "-7"]).await, int(-2), "{}", context);
        assert_eq!(c.call(&["HGET", "h", "n"]).await, bulk("-2"), "{}", context);
        assert_eq!(c.call(&["HSET", "h", "t", "abc", "big", "9223372036854775807", "padded", "007"]).await, int(3), "{}", context);
        assert_eq!(error_of(&c.call(&["HINCRBY", "h", "t", "1"]).await), "ERR hash value is not an integer", "{}", context);
        assert_eq!(error_of(&c.call(&["HINCRBY", "h", "padded", "1"]).await), "ERR hash value is not an integer", "{}", context);
        assert_eq!(
            error_of(&c.call(&["HINCRBY", "h", "big", "1"]).await),
            "ERR increment or decrement would overflow",
            "{}",
            context
        );
        assert_eq!(c.call(&["HINCRBY", "h", "big", "-1"]).await, int(9223372036854775806), "{}", context);
        for bad in ["x", "1.5", "", "9223372036854775808", " 1"] {
            assert_eq!(
                error_of(&c.call(&["HINCRBY", "h", "n", bad]).await),
                "ERR value is not an integer or out of range",
                "{} {:?}",
                context,
                bad
            );
        }
        // Nothing changed by the refused ones.
        assert_eq!(c.call(&["HGET", "h", "t"]).await, bulk("abc"), "{}", context);
        assert_eq!(c.call(&["HKEYS", "h"]).await, bulks(&["big", "n", "padded", "t"]), "{}", context);
        assert_eq!(c.call(&["HVALS", "h"]).await, bulks(&["9223372036854775806", "-2", "007", "abc"]), "{}", context);
        assert_eq!(c.call(&["HKEYS", "nokey"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["HVALS", "nokey"]).await, bulks(&[]), "{}", context);

        // Sorted sets.
        assert_eq!(c.call(&["ZADD", "z", "1", "a", "2", "b", "3", "c", "4", "d"]).await, int(4), "{}", context);
        assert_eq!(c.call(&["ZINCRBY", "z", "2.5", "a"]).await, bulk("3.5"), "{}", context);
        assert_eq!(c.call(&["ZINCRBY", "z", "1", "new"]).await, bulk("1"), "{}", context);
        assert_eq!(c.call(&["ZINCRBY", "made", "-0.5", "m"]).await, bulk("-0.5"), "{}", context);
        assert_eq!(c.call(&["ZINCRBY", "made", "0.5", "m"]).await, bulk("0"), "{}", context);
        assert_eq!(c.call(&["ZINCRBY", "made", "inf", "m"]).await, bulk("inf"), "{}", context);
        assert_eq!(
            error_of(&c.call(&["ZINCRBY", "made", "-inf", "m"]).await),
            "ERR resulting score is not a number (NaN)",
            "{}",
            context
        );
        assert_eq!(c.call(&["ZSCORE", "made", "m"]).await, bulk("inf"), "{}", context);
        for bad in ["nan", "x", "", "1,5"] {
            assert_eq!(error_of(&c.call(&["ZINCRBY", "z", bad, "a"]).await), "ERR value is not a valid float", "{} {:?}", context, bad);
        }
        // new 1, b 2, c 3, a 3.5, d 4
        assert_eq!(
            c.call(&["ZRANGE", "z", "0", "-1", "WITHSCORES"]).await,
            bulks(&["new", "1", "b", "2", "c", "3", "a", "3.5", "d", "4"]),
            "{}",
            context
        );
        assert_eq!(c.call(&["ZREVRANGE", "z", "0", "-1"]).await, bulks(&["d", "a", "c", "b", "new"]), "{}", context);
        assert_eq!(c.call(&["ZREVRANGE", "z", "0", "1", "WITHSCORES"]).await, bulks(&["d", "4", "a", "3.5"]), "{}", context);
        assert_eq!(c.call(&["ZREVRANGE", "z", "-2", "-1"]).await, bulks(&["b", "new"]), "{}", context);
        assert_eq!(c.call(&["ZREVRANGE", "z", "3", "100"]).await, bulks(&["b", "new"]), "{}", context);
        assert_eq!(c.call(&["ZREVRANGE", "z", "5", "9"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["ZREVRANGE", "nokey", "0", "-1"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["ZRANGE", "z", "0", "1", "REV"]).await, bulks(&["d", "a"]), "{}", context);
        assert_eq!(c.call(&["ZRANGE", "z", "0", "0", "withscores", "rev"]).await, bulks(&["d", "4"]), "{}", context);
        assert_eq!(c.call(&["ZRANGEBYSCORE", "z", "2", "3.5"]).await, bulks(&["b", "c", "a"]), "{}", context);
        assert_eq!(c.call(&["ZRANGEBYSCORE", "z", "(2", "(3.5"]).await, bulks(&["c"]), "{}", context);
        assert_eq!(c.call(&["ZRANGEBYSCORE", "z", "(1", "+inf"]).await, bulks(&["b", "c", "a", "d"]), "{}", context);
        assert_eq!(c.call(&["ZRANGEBYSCORE", "z", "-inf", "inf"]).await, bulks(&["new", "b", "c", "a", "d"]), "{}", context);
        assert_eq!(c.call(&["ZRANGEBYSCORE", "z", "3", "2"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["ZRANGEBYSCORE", "z", "(3", "(3"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["ZRANGEBYSCORE", "z", "5", "+inf"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["ZRANGEBYSCORE", "nokey", "-inf", "+inf"]).await, bulks(&[]), "{}", context);
        assert_eq!(
            c.call(&["ZRANGEBYSCORE", "z", "-inf", "+inf", "WITHSCORES", "LIMIT", "1", "2"]).await,
            bulks(&["b", "2", "c", "3"]),
            "{}",
            context
        );
        assert_eq!(
            c.call(&["ZRANGEBYSCORE", "z", "-inf", "+inf", "limit", "3", "-1", "withscores"]).await,
            bulks(&["a", "3.5", "d", "4"]),
            "{}",
            context
        );
        assert_eq!(c.call(&["ZRANGEBYSCORE", "z", "-inf", "+inf", "LIMIT", "0", "0"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["ZRANGEBYSCORE", "z", "-inf", "+inf", "LIMIT", "9", "2"]).await, bulks(&[]), "{}", context);
        // As in Redis: a negative offset selects nothing.
        assert_eq!(c.call(&["ZRANGEBYSCORE", "z", "-inf", "+inf", "LIMIT", "-1", "2"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["ZREVRANGEBYSCORE", "z", "+inf", "-inf"]).await, bulks(&["d", "a", "c", "b", "new"]), "{}", context);
        assert_eq!(c.call(&["ZREVRANGEBYSCORE", "z", "3.5", "(1"]).await, bulks(&["a", "c", "b"]), "{}", context);
        assert_eq!(c.call(&["ZREVRANGEBYSCORE", "z", "(4", "2", "WITHSCORES", "LIMIT", "1", "5"]).await, bulks(&["c", "3", "b", "2"]), "{}", context);
        assert_eq!(c.call(&["ZREVRANGEBYSCORE", "z", "2", "3.5"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["ZCOUNT", "z", "-inf", "+inf"]).await, int(5), "{}", context);
        assert_eq!(c.call(&["ZCOUNT", "z", "2", "(4"]).await, int(3), "{}", context);
        assert_eq!(c.call(&["ZCOUNT", "z", "(4", "+inf"]).await, int(0), "{}", context);
        assert_eq!(c.call(&["ZCOUNT", "nokey", "0", "1"]).await, int(0), "{}", context);
        assert_eq!(c.call(&["ZRANK", "z", "new"]).await, int(0), "{}", context);
        assert_eq!(c.call(&["ZRANK", "z", "a"]).await, int(3), "{}", context);
        assert_eq!(c.call(&["ZRANK", "z", "d"]).await, int(4), "{}", context);
        assert_eq!(c.call(&["ZRANK", "z", "nope"]).await, Value::Nil, "{}", context);
        assert_eq!(c.call(&["ZRANK", "nokey", "a"]).await, Value::Nil, "{}", context);
        for bad in [["a", "1"], ["1", "b"], ["[1", "2"], ["1", "nan"], ["", "1"], ["((1", "2"]] {
            for command in ["ZRANGEBYSCORE", "ZREVRANGEBYSCORE", "ZCOUNT"] {
                assert_eq!(
                    error_of(&c.call(&[command, "z", bad[0], bad[1]]).await),
                    "ERR min or max is not a float",
                    "{} {} {:?}",
                    context,
                    command,
                    bad
                );
            }
        }
        for options in [&["LIMIT", "1"][..], &["LIMIT"], &["WITHSCORE"], &["LIMIT", "0", "1", "extra"]] {
            let mut command = vec!["ZRANGEBYSCORE", "z", "0", "1"];
            command.extend_from_slice(options);
            assert_eq!(error_of(&c.call(&command).await), "ERR syntax error", "{} {:?}", context, options);
        }
        assert_eq!(
            error_of(&c.call(&["ZRANGEBYSCORE", "z", "0", "1", "LIMIT", "a", "1"]).await),
            "ERR value is not an integer or out of range",
            "{}",
            context
        );

        // Streams.
        for id in ["1-1", "2-1", "2-2", "3-1"] {
            assert_eq!(c.call(&["XADD", "x", id, "f", id]).await, bulk(id), "{}", context);
        }
        let entry = |id: &str| Value::Array(vec![bulk(id), bulks(&["f", id])]);
        assert_eq!(
            c.call(&["XREVRANGE", "x", "+", "-"]).await,
            Value::Array(vec![entry("3-1"), entry("2-2"), entry("2-1"), entry("1-1")]),
            "{}",
            context
        );
        assert_eq!(
            c.call(&["XREVRANGE", "x", "+", "-", "COUNT", "2"]).await,
            Value::Array(vec![entry("3-1"), entry("2-2")]),
            "{}",
            context
        );
        assert_eq!(c.call(&["XREVRANGE", "x", "2", "1"]).await, Value::Array(vec![entry("2-2"), entry("2-1"), entry("1-1")]), "{}", context);
        assert_eq!(c.call(&["XREVRANGE", "x", "2-1", "2-1"]).await, Value::Array(vec![entry("2-1")]), "{}", context);
        // The greater ID comes first: the other way round selects nothing.
        assert_eq!(c.call(&["XREVRANGE", "x", "-", "+"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["XREVRANGE", "x", "1", "2"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["XREVRANGE", "x", "+", "-", "COUNT", "0"]).await, bulks(&[]), "{}", context);
        assert_eq!(c.call(&["XREVRANGE", "nokey", "+", "-"]).await, bulks(&[]), "{}", context);
        assert!(error_of(&c.call(&["XREVRANGE", "x", "+", "bad"]).await).contains("Invalid stream ID"), "{}", context);
        // The line protocol gets the flat shape, as for XRANGE.
        assert_eq!(c.lines("XREVRANGE x + - COUNT 2", 6).await, ["3-1", "f", "3-1", "2-2", "f", "2-2"], "{}", context);

        // UNLINK is DEL.
        assert_eq!(c.call(&["UNLINK", "s", "h", "nokey", "s"]).await, int(2), "{}", context);
        assert_eq!(c.call(&["EXISTS", "s", "h"]).await, int(0), "{}", context);
        assert_eq!(c.call(&["UNLINK", "z", "x", "made", "u"]).await, int(4), "{}", context);
        assert_eq!(c.call(&["DBSIZE"]).await, int(0), "{}", context);

        server.shut_down().await;
    }
}

#[tokio::test]
async fn a_key_of_another_type_and_a_wrong_number_of_arguments_are_refused() {
    for (kind, format) in kinds_and_formats() {
        let server = start(kind, format).await;
        let mut c = server.connect().await;
        let context = format!("{:?}, format {}", kind, format);
        assert_eq!(c.call(&["SET", "s", "text"]).await, ok(), "{}", context);
        assert_eq!(c.call(&["RPUSH", "l", "item"]).await, int(1), "{}", context);
        let on_a_string: [&[&str]; 14] = [
            &["LINDEX", "s", "0"],
            &["LTRIM", "s", "0", "1"],
            &["HINCRBY", "s", "f", "1"],
            &["HKEYS", "s"],
            &["HVALS", "s"],
            &["ZINCRBY", "s", "1", "m"],
            &["ZRANGEBYSCORE", "s", "0", "1"],
            &["ZRANGEBYSCORE", "s", "0", "1", "LIMIT", "0", "0"],
            &["ZREVRANGEBYSCORE", "s", "1", "0"],
            &["ZREVRANGE", "s", "0", "-1"],
            &["ZRANGE", "s", "0", "-1", "REV"],
            &["ZCOUNT", "s", "0", "1"],
            &["ZRANK", "s", "m"],
            &["XREVRANGE", "s", "+", "-"],
        ];
        for command in on_a_string {
            assert_eq!(error_of(&c.call(command).await), WRONGTYPE, "{} {:?}", context, command);
        }
        assert_eq!(error_of(&c.call(&["GETRANGE", "l", "0", "-1"]).await), WRONGTYPE, "{}", context);
        // Nothing was changed by a refused write.
        assert_eq!(c.call(&["GET", "s"]).await, bulk("text"), "{}", context);

        let wrong_arity: [(&str, &[&str]); 16] = [
            ("getrange", &["GETRANGE", "s", "0"]),
            ("lindex", &["LINDEX", "l"]),
            ("ltrim", &["LTRIM", "l", "0"]),
            ("hincrby", &["HINCRBY", "h", "f"]),
            ("hkeys", &["HKEYS"]),
            ("hvals", &["HVALS", "h", "extra"]),
            ("zincrby", &["ZINCRBY", "z", "1"]),
            ("zrevrange", &["ZREVRANGE", "z", "0"]),
            ("zrangebyscore", &["ZRANGEBYSCORE", "z", "0"]),
            ("zrevrangebyscore", &["ZREVRANGEBYSCORE", "z"]),
            ("zcount", &["ZCOUNT", "z", "0"]),
            ("zrank", &["ZRANK", "z"]),
            ("zrank", &["ZRANK", "z", "m", "WITHSCORE"]),
            ("xrevrange", &["XREVRANGE", "x", "+"]),
            ("unlink", &["UNLINK"]),
            ("lindex", &["LINDEX", "l", "0", "1"]),
        ];
        for (name, command) in wrong_arity {
            assert_eq!(
                error_of(&c.call(command).await),
                format!("ERR wrong number of arguments for '{}' command", name),
                "{} {:?}",
                context,
                command
            );
        }
        for command in [&["LINDEX", "l", "x"][..], &["LTRIM", "l", "0", "x"], &["GETRANGE", "s", "a", "1"], &["ZREVRANGE", "z", "0", "1.5"]] {
            assert_eq!(
                error_of(&c.call(command).await),
                "ERR value is not an integer or out of range",
                "{} {:?}",
                context,
                command
            );
        }
        // The line protocol reaches the same commands.
        assert_eq!(c.line("HINCRBY counters hits 3").await, c.line("HINCRBY other hits 3").await, "{}", context);
        assert_eq!(c.call(&["HGET", "counters", "hits"]).await, bulk("3"), "{}", context);
        assert_eq!(c.line("lindex l 0").await, c.line("ECHO item").await, "{}", context);
        assert_eq!(c.line("zrangebyscore nokey (1 +inf withscores limit 0 5").await, c.line("SMEMBERS nokey").await, "{}", context);
        assert_eq!(c.line("UNLINK counters other").await, c.line("HLEN wide").await.replace('0', "2"), "{}", context);
        server.shut_down().await;
    }
}

/// A deterministic generator: xorshift.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

fn texts(reply: &Value) -> Vec<String> {
    reply.items().iter().map(Value::text).collect()
}

async fn texts_of(c: &mut Client, command: &[String]) -> Vec<String> {
    let command: Vec<&str> = command.iter().map(String::as_str).collect();
    texts(&c.call(&command).await)
}

fn words(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| part.to_string()).collect()
}

/// The replies to a sorted set's read commands, compared with a model kept
/// here: a list of `(score, member)` sorted the way `ZRANGE` orders them.
async fn check_zset(c: &mut Client, key: &str, model: &[(i64, String)], rng: &mut Rng, context: &str) {
    let mut sorted: Vec<(i64, String)> = model.to_vec();
    sorted.sort();
    let all = texts_of(c, &words(&["ZRANGE", key, "0", "-1"])).await;
    assert_eq!(all, sorted.iter().map(|(_, member)| member.clone()).collect::<Vec<_>>(), "{}", context);
    let reversed = texts_of(c, &words(&["ZREVRANGE", key, "0", "-1"])).await;
    assert_eq!(reversed, all.iter().rev().cloned().collect::<Vec<_>>(), "{}", context);

    for _ in 0..40 {
        let (low, high) = (rng.below(14) as i64 - 3, rng.below(14) as i64 - 3);
        let (low_open, high_open) = (rng.below(3) == 0, rng.below(3) == 0);
        let bound = |value: i64, open: bool| match (value, open) {
            (-3, false) => "-inf".to_string(),
            (10, false) => "+inf".to_string(),
            (value, true) => format!("({}", value),
            (value, false) => value.to_string(),
        };
        let inside = |score: i64| {
            let above = if low == -3 && !low_open { true } else if low_open { score > low } else { score >= low };
            let below = if high == 10 && !high_open { true } else if high_open { score < high } else { score <= high };
            above && below
        };
        let expected: Vec<&(i64, String)> = sorted.iter().filter(|(score, _)| inside(*score)).collect();
        let (low, high) = (bound(low, low_open), bound(high, high_open));
        let what = format!("{} {} {}..{}", context, key, low, high);

        let count = c.call(&["ZCOUNT", key, &low, &high]).await;
        assert_eq!(count, int(expected.len() as i64), "ZCOUNT {}", what);

        let (offset, limit) = (rng.below(6) as usize, rng.below(8) as i64 - 1);
        let limited = rng.below(2) == 0;
        let with_scores = rng.below(2) == 0;
        for rev in [false, true] {
            let mut command = if rev {
                words(&["ZREVRANGEBYSCORE", key, &high, &low])
            } else {
                words(&["ZRANGEBYSCORE", key, &low, &high])
            };
            if with_scores {
                command.push("WITHSCORES".to_string());
            }
            if limited {
                command.extend(words(&["LIMIT", &offset.to_string(), &limit.to_string()]));
            }
            let mut wanted: Vec<&(i64, String)> = expected.clone();
            if rev {
                wanted.reverse();
            }
            if limited {
                let take = if limit < 0 { usize::MAX } else { limit as usize };
                wanted = wanted.into_iter().skip(offset).take(take).collect();
            }
            let mut flat = Vec::new();
            for (score, member) in wanted {
                flat.push(member.clone());
                if with_scores {
                    flat.push(score.to_string());
                }
            }
            assert_eq!(texts_of(c, &command).await, flat, "{:?} {}", command, what);
        }

        let (start, stop) = (rng.below(12) as i64 - 6, rng.below(12) as i64 - 6);
        let window = texts_of(c, &words(&["ZREVRANGE", key, &start.to_string(), &stop.to_string(), "WITHSCORES"])).await;
        let len = sorted.len() as i64;
        let from = if start < 0 { (len + start).max(0) } else { start.min(len) };
        let to = if stop < 0 { len + stop } else { stop.min(len - 1) };
        let mut flat = Vec::new();
        if from <= to {
            for (score, member) in sorted.iter().rev().skip(from as usize).take((to - from + 1) as usize) {
                flat.push(member.clone());
                flat.push(score.to_string());
            }
        }
        assert_eq!(window, flat, "ZREVRANGE {} {} {}", start, stop, what);
    }
    for (rank, (_, member)) in sorted.iter().enumerate() {
        if rank % 7 == 0 || rank + 1 == sorted.len() {
            assert_eq!(c.call(&["ZRANK", key, member]).await, int(rank as i64), "ZRANK {} {}", member, context);
        }
    }
    assert_eq!(c.call(&["ZRANK", key, "not a member"]).await, Value::Nil, "{}", context);
}

/// Sorted sets on both sides of the threshold at which format 2 stores a
/// collection per element (128 entries), changed by `ZADD`, `ZINCRBY` and
/// `ZREM`, then read every way the new commands can.
#[tokio::test]
async fn ranges_by_score_agree_with_a_model_at_every_size() {
    for (kind, format) in kinds_and_formats() {
        let server = start(kind, format).await;
        let mut c = server.connect().await;
        for size in [3usize, 40, 129, 400] {
            let context = format!("{:?}, format {}, {} members", kind, format, size);
            let mut rng = Rng(0x9e3779b97f4a7c15 ^ size as u64);
            let key = format!("z{}", size);
            let mut model: Vec<(i64, String)> = Vec::new();
            for i in 0..size {
                let score = rng.below(10) as i64 - 1;
                let member = format!("m{:04}", i);
                assert_eq!(c.call(&["ZADD", &key, &score.to_string(), &member]).await, int(1), "{}", context);
                model.push((score, member));
            }
            check_zset(&mut c, &key, &model, &mut rng, &context).await;
            // Scores moved by ZINCRBY, members made by it, members removed.
            for round in 0..size / 2 + 2 {
                let at = rng.below(model.len() as u64) as usize;
                let delta = rng.below(7) as i64 - 3;
                model[at].0 += delta;
                model[at].0 = model[at].0.clamp(-2, 9);
                let wanted = model[at].0;
                // The clamp is the model's: send the increment that gets there.
                let current: f64 = c.call(&["ZSCORE", &key, &model[at].1]).await.text().parse().unwrap();
                let reply = c.call(&["ZINCRBY", &key, &(wanted as f64 - current).to_string(), &model[at].1]).await;
                assert_eq!(reply, bulk(&wanted.to_string()), "{}", context);
                if round % 5 == 0 {
                    let member = format!("made{:04}", round);
                    assert_eq!(c.call(&["ZINCRBY", &key, "2", &member]).await, bulk("2"), "{}", context);
                    model.push((2, member));
                }
                if round % 9 == 4 && model.len() > 2 {
                    let gone = model.swap_remove(rng.below(model.len() as u64) as usize);
                    assert_eq!(c.call(&["ZREM", &key, &gone.1]).await, int(1), "{}", context);
                }
            }
            assert_eq!(c.call(&["ZCARD", &key]).await, int(model.len() as i64), "{}", context);
            check_zset(&mut c, &key, &model, &mut rng, &context).await;
        }
        if format == 2 {
            assert!(server.storage.check().unwrap().unwrap().is_clean(), "{:?}: the database is not consistent", kind);
        }
        server.shut_down().await;
    }
}

/// `LINDEX` at every index and `LTRIM` to every kind of window, on lists on
/// both sides of the per-element threshold, against a `Vec`.
#[tokio::test]
async fn lindex_and_ltrim_agree_with_a_model_at_every_size() {
    for (kind, format) in kinds_and_formats() {
        let server = start(kind, format).await;
        let mut c = server.connect().await;
        for size in [1usize, 7, 129, 500] {
            let context = format!("{:?}, format {}, {} items", kind, format, size);
            let mut rng = Rng(0xd1b54a32d192ed03 ^ size as u64);
            let key = format!("l{}", size);
            let mut model: Vec<String> = Vec::new();
            // Built from both ends, so that a per-element list has items on
            // both sides of its first position.
            for i in 0..size {
                let item = format!("item {}", i);
                if i % 3 == 0 {
                    c.call(&["LPUSH", &key, &item]).await;
                    model.insert(0, item);
                } else {
                    c.call(&["RPUSH", &key, &item]).await;
                    model.push(item);
                }
            }
            loop {
                let len = model.len() as i64;
                for index in [0, 1, len / 2, len - 1, len, -1, -len, -len - 1, len + 5] {
                    let position = if index < 0 { len + index } else { index };
                    let expected = if (0..len).contains(&position) { bulk(&model[position as usize]) } else { Value::Nil };
                    assert_eq!(c.call(&["LINDEX", &key, &index.to_string()]).await, expected, "LINDEX {} {}", index, context);
                }
                if model.is_empty() {
                    break;
                }
                // Trims that drop a little from one end or both, and at the
                // end one that drops everything.
                let (start, stop) = match rng.below(6) {
                    0 => (rng.below(4) as i64, -1),
                    1 => (0, -1 - rng.below(4) as i64),
                    2 => (rng.below(3) as i64, len - 1 - rng.below(3) as i64),
                    3 => (-(len - rng.below(3) as i64).max(1), -1),
                    4 if len < 6 => (len, len + 3),
                    _ => (1, len - 2),
                };
                assert_eq!(c.call(&["LTRIM", &key, &start.to_string(), &stop.to_string()]).await, ok(), "{}", context);
                let from = if start < 0 { (len + start).max(0) } else { start.min(len) };
                let to = if stop < 0 { len + stop } else { stop.min(len - 1) };
                model = if from <= to { model[from as usize..=to as usize].to_vec() } else { Vec::new() };
                assert_eq!(c.call(&["LLEN", &key]).await, int(model.len() as i64), "LTRIM {} {} {}", start, stop, context);
                assert_eq!(texts(&c.call(&["LRANGE", &key, "0", "-1"]).await), model, "LTRIM {} {} {}", start, stop, context);
                assert_eq!(c.call(&["EXISTS", &key]).await, int(i64::from(!model.is_empty())), "{}", context);
            }
            // The key is free for any type again.
            assert_eq!(c.call(&["SET", &key, "now a string"]).await, ok(), "{}", context);
        }
        if format == 2 {
            assert!(server.storage.check().unwrap().unwrap().is_clean(), "{:?}: the database is not consistent", kind);
        }
        server.shut_down().await;
    }
}

/// `HKEYS`, `HVALS`, `HINCRBY` and `XREVRANGE` on collections on both sides
/// of the per-element threshold.
#[tokio::test]
async fn hashes_and_streams_agree_with_a_model_at_every_size() {
    for (kind, format) in kinds_and_formats() {
        let server = start(kind, format).await;
        let mut c = server.connect().await;
        for size in [2usize, 129, 300] {
            let context = format!("{:?}, format {}, {} entries", kind, format, size);
            let hash = format!("h{}", size);
            let mut model = std::collections::BTreeMap::new();
            for i in 0..size {
                let field = format!("f{:04}", (i * 7919) % 10_000);
                let amount = i as i64 * 3 - 100;
                assert_eq!(c.call(&["HINCRBY", &hash, &field, &amount.to_string()]).await, int(amount), "{}", context);
                model.insert(field, amount);
            }
            for (round, (field, amount)) in model.iter_mut().enumerate() {
                if round % 3 == 0 {
                    *amount -= 1000;
                    assert_eq!(c.call(&["HINCRBY", &hash, field, "-1000"]).await, int(*amount), "{}", context);
                }
            }
            assert_eq!(c.call(&["HLEN", &hash]).await, int(size as i64), "{}", context);
            assert_eq!(texts(&c.call(&["HKEYS", &hash]).await), model.keys().cloned().collect::<Vec<_>>(), "{}", context);
            assert_eq!(
                texts(&c.call(&["HVALS", &hash]).await),
                model.values().map(|amount| amount.to_string()).collect::<Vec<_>>(),
                "{}",
                context
            );

            let stream = format!("x{}", size);
            for i in 0..size {
                c.call(&["XADD", &stream, &format!("{}-{}", 1 + i / 3, i % 3), "n", &i.to_string()]).await;
            }
            let forward = c.call(&["XRANGE", &stream, "-", "+"]).await;
            let mut expected: Vec<Value> = forward.items().to_vec();
            expected.reverse();
            assert_eq!(c.call(&["XREVRANGE", &stream, "+", "-"]).await, Value::Array(expected.clone()), "{}", context);
            assert_eq!(
                c.call(&["XREVRANGE", &stream, "+", "-", "COUNT", "5"]).await,
                Value::Array(expected.iter().take(5).cloned().collect()),
                "{}",
                context
            );
            // The last entry: what XREVRANGE is mostly used for.
            assert_eq!(
                c.call(&["XREVRANGE", &stream, "+", "-", "COUNT", "1"]).await,
                Value::Array(expected.iter().take(1).cloned().collect()),
                "{}",
                context
            );
            let middle = c.call(&["XRANGE", &stream, "2", "20-1"]).await;
            let mut expected: Vec<Value> = middle.items().to_vec();
            expected.reverse();
            assert_eq!(c.call(&["XREVRANGE", &stream, "20-1", "2"]).await, Value::Array(expected.clone()), "{}", context);
            assert_eq!(
                c.call(&["XREVRANGE", &stream, "20-1", "2", "COUNT", "4"]).await,
                Value::Array(expected.into_iter().take(4).collect()),
                "{}",
                context
            );
        }
        if format == 2 {
            assert!(server.storage.check().unwrap().unwrap().is_clean(), "{:?}: the database is not consistent", kind);
        }
        server.shut_down().await;
    }
}

/// Inside `MULTI` every command sees what the commands before it in the
/// same transaction did, also to a collection stored per element, and a
/// command that is refused leaves the others alone.
#[tokio::test]
async fn the_commands_work_in_a_transaction_and_see_its_earlier_writes() {
    for kind in KINDS {
        let server = start(kind, 2).await;
        let mut c = server.connect().await;
        // Stored per element before the transaction begins.
        let mut zadd = words(&["ZADD", "big"]);
        let mut rpush = words(&["RPUSH", "long"]);
        let mut hset = words(&["HSET", "wide"]);
        for i in 0..200 {
            zadd.extend([i.to_string(), format!("m{:03}", i)]);
            rpush.push(format!("i{:03}", i));
            hset.extend([format!("f{:03}", i), i.to_string()]);
        }
        for command in [&zadd, &rpush, &hset] {
            let command: Vec<&str> = command.iter().map(String::as_str).collect();
            assert_eq!(c.call(&command).await, int(200), "{:?}", kind);
        }
        for id in ["1-0", "2-0"] {
            c.call(&["XADD", "x", id, "f", "v"]).await;
        }
        c.call(&["SET", "s", "0123456789"]).await;

        let queued = Value::Simple("QUEUED".to_string());
        let commands: Vec<(Vec<&str>, Value)> = vec![
            (vec!["ZINCRBY", "big", "1000", "m000"], bulk("1000")),
            (vec!["ZRANK", "big", "m000"], int(199)),
            (vec!["ZRANK", "big", "m001"], int(0)),
            (vec!["ZADD", "big", "0.5", "half"], int(1)),
            (vec!["ZRANGEBYSCORE", "big", "-inf", "(2"], bulks(&["half", "m001"])),
            (vec!["ZREVRANGE", "big", "0", "1", "WITHSCORES"], bulks(&["m000", "1000", "m199", "199"])),
            (vec!["ZREVRANGEBYSCORE", "big", "+inf", "198", "LIMIT", "1", "5"], bulks(&["m199", "m198"])),
            (vec!["ZCOUNT", "big", "0", "10"], int(11)),
            (vec!["ZREM", "big", "m005"], int(1)),
            (vec!["ZCOUNT", "big", "0", "10"], int(10)),
            (vec!["ZRANK", "big", "m006"], int(5)),
            (vec!["ZINCRBY", "small", "3", "a"], bulk("3")),
            (vec!["ZINCRBY", "small", "-1", "a"], bulk("2")),
            (vec!["ZRANGEBYSCORE", "small", "2", "2", "WITHSCORES"], bulks(&["a", "2"])),
            (vec!["LTRIM", "long", "10", "-11"], ok()),
            (vec!["LLEN", "long"], int(180)),
            (vec!["LINDEX", "long", "0"], bulk("i010")),
            (vec!["LINDEX", "long", "-1"], bulk("i189")),
            (vec!["LPUSH", "long", "head"], int(181)),
            (vec!["LINDEX", "long", "0"], bulk("head")),
            (vec!["LINDEX", "long", "1"], bulk("i010")),
            (vec!["LTRIM", "long", "0", "1"], ok()),
            (vec!["LRANGE", "long", "0", "-1"], bulks(&["head", "i010"])),
            (vec!["LTRIM", "long", "5", "6"], ok()),
            (vec!["EXISTS", "long"], int(0)),
            (vec!["LINDEX", "long", "0"], Value::Nil),
            (vec!["HINCRBY", "wide", "f007", "10"], int(17)),
            (vec!["HINCRBY", "wide", "f007", "10"], int(27)),
            (vec!["HGET", "wide", "f007"], bulk("27")),
            (vec!["HINCRBY", "wide", "new", "-4"], int(-4)),
            (vec!["HLEN", "wide"], int(201)),
            (vec!["HSET", "wide", "word", "text"], int(1)),
            (vec!["HINCRBY", "wide", "word", "1"], Value::Error("ERR hash value is not an integer".to_string())),
            (vec!["HINCRBY", "tiny", "n", "2"], int(2)),
            (vec!["HKEYS", "tiny"], bulks(&["n"])),
            (vec!["HVALS", "tiny"], bulks(&["2"])),
            (vec!["XADD", "x", "3-0", "f", "w"], bulk("3-0")),
            (
                vec!["XREVRANGE", "x", "+", "-", "COUNT", "2"],
                Value::Array(vec![
                    Value::Array(vec![bulk("3-0"), bulks(&["f", "w"])]),
                    Value::Array(vec![bulk("2-0"), bulks(&["f", "v"])]),
                ]),
            ),
            (vec!["APPEND", "s", "ab"], int(12)),
            (vec!["GETRANGE", "s", "-4", "-1"], bulk("89ab")),
            (vec!["UNLINK", "s", "small", "nokey"], int(2)),
            (vec!["GETRANGE", "s", "0", "-1"], bulk("")),
            (vec!["ZRANK", "small", "a"], Value::Nil),
            (vec!["LINDEX", "wide", "0"], Value::Error(WRONGTYPE.to_string())),
        ];
        assert_eq!(c.call(&["MULTI"]).await, ok(), "{:?}", kind);
        for (command, _) in &commands {
            assert_eq!(c.call(command).await, queued, "{:?} {:?}", kind, command);
        }
        let replies = c.call(&["EXEC"]).await;
        for ((command, expected), reply) in commands.iter().zip(replies.items()) {
            assert_eq!(reply, expected, "{:?} {:?}", kind, command);
        }
        assert_eq!(replies.items().len(), commands.len(), "{:?}", kind);

        // What the transaction left is what the commands show afterwards.
        assert_eq!(c.call(&["ZCARD", "big"]).await, int(200), "{:?}", kind);
        assert_eq!(c.call(&["ZRANK", "big", "m000"]).await, int(199), "{:?}", kind);
        assert_eq!(c.call(&["ZRANGEBYSCORE", "big", "-inf", "(2"]).await, bulks(&["half", "m001"]), "{:?}", kind);
        assert_eq!(c.call(&["EXISTS", "long", "s", "small"]).await, int(0), "{:?}", kind);
        assert_eq!(c.call(&["HGET", "wide", "f007"]).await, bulk("27"), "{:?}", kind);
        assert_eq!(c.call(&["HGET", "wide", "word"]).await, bulk("text"), "{:?}", kind);
        assert_eq!(c.call(&["XLEN", "x"]).await, int(3), "{:?}", kind);
        assert!(server.storage.check().unwrap().unwrap().is_clean(), "{:?}: the database is not consistent", kind);

        // A command with a syntax error is refused when it is queued, and
        // the transaction is not run.
        assert_eq!(c.call(&["MULTI"]).await, ok(), "{:?}", kind);
        assert_eq!(c.call(&["HINCRBY", "wide", "f001", "1"]).await, queued, "{:?}", kind);
        assert_eq!(error_of(&c.call(&["ZRANGEBYSCORE", "big", "x", "1"]).await), "ERR min or max is not a float", "{:?}", kind);
        assert!(error_of(&c.call(&["EXEC"]).await).starts_with("EXECABORT"), "{:?}", kind);
        assert_eq!(c.call(&["HGET", "wide", "f001"]).await, bulk("1"), "{:?}", kind);

        // A write by one of the new commands is a write to a watched key.
        for write in [&["HINCRBY", "wide", "f002", "1"][..], &["ZINCRBY", "big", "1", "m002"], &["LTRIM", "watched", "0", "0"], &["UNLINK", "wide"]] {
            c.call(&["DEL", "watched"]).await;
            c.call(&["RPUSH", "watched", "a", "b"]).await;
            let key = write[1];
            assert_eq!(c.call(&["WATCH", key]).await, ok(), "{:?}", kind);
            let mut other = server.connect().await;
            assert!(!matches!(other.call(write).await, Value::Error(_)), "{:?} {:?}", kind, write);
            assert_eq!(c.call(&["MULTI"]).await, ok(), "{:?}", kind);
            assert_eq!(c.call(&["PING"]).await, queued, "{:?}", kind);
            assert_eq!(c.call(&["EXEC"]).await, Value::NilArray, "{:?} {:?}: the watch did not see the write", kind, write);
        }
        server.shut_down().await;
    }
}

/// A write by one of the new commands keeps the expiry time the key has,
/// an expired key is an absent one, and `LTRIM` to nothing removes the key
/// with its expiry time. Format 2: format 1 has no expiry.
#[tokio::test]
async fn the_writers_keep_the_expiry_time_of_the_key() {
    for kind in KINDS {
        let server = start(kind, 2).await;
        let mut c = server.connect().await;
        for size in [3usize, 200] {
            let context = format!("{:?}, {} entries", kind, size);
            let mut hset = words(&["HSET", "h"]);
            let mut zadd = words(&["ZADD", "z"]);
            let mut rpush = words(&["RPUSH", "l"]);
            for i in 0..size {
                hset.extend([format!("f{}", i), i.to_string()]);
                zadd.extend([i.to_string(), format!("m{}", i)]);
                rpush.push(format!("i{}", i));
            }
            for command in [&hset, &zadd, &rpush] {
                let command: Vec<&str> = command.iter().map(String::as_str).collect();
                assert_eq!(c.call(&command).await, int(size as i64), "{}", context);
            }
            for key in ["h", "z", "l"] {
                assert_eq!(c.call(&["EXPIRE", key, "1000"]).await, int(1), "{}", context);
            }
            assert_eq!(c.call(&["HINCRBY", "h", "f1", "5"]).await, int(6), "{}", context);
            assert_eq!(c.call(&["HINCRBY", "h", "fresh", "5"]).await, int(5), "{}", context);
            assert_eq!(c.call(&["ZINCRBY", "z", "5", "m1"]).await, bulk("6"), "{}", context);
            assert_eq!(c.call(&["ZINCRBY", "z", "5", "fresh"]).await, bulk("5"), "{}", context);
            assert_eq!(c.call(&["LTRIM", "l", "1", "-1"]).await, ok(), "{}", context);
            assert_eq!(c.call(&["LLEN", "l"]).await, int(size as i64 - 1), "{}", context);
            for key in ["h", "z", "l"] {
                let ttl = c.call(&["TTL", key]).await.int();
                assert!((900..=1000).contains(&ttl), "{} {}: TTL {} after a write", context, key, ttl);
            }
            // Emptied: gone, and what is made there next has no expiry time.
            assert_eq!(c.call(&["LTRIM", "l", "1", "0"]).await, ok(), "{}", context);
            assert_eq!(c.call(&["TTL", "l"]).await, int(-2), "{}", context);
            assert_eq!(c.call(&["RPUSH", "l", "again"]).await, int(1), "{}", context);
            assert_eq!(c.call(&["TTL", "l"]).await, int(-1), "{}", context);

            // Expired: every command finds nothing, and the writers start
            // from nothing, without an expiry time.
            for key in ["h", "z", "l"] {
                assert_eq!(c.call(&["PEXPIRE", key, "1"]).await, int(1), "{}", context);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert_eq!(c.call(&["LINDEX", "l", "0"]).await, Value::Nil, "{}", context);
            assert_eq!(c.call(&["HKEYS", "h"]).await, bulks(&[]), "{}", context);
            assert_eq!(c.call(&["ZRANK", "z", "m1"]).await, Value::Nil, "{}", context);
            assert_eq!(c.call(&["ZCOUNT", "z", "-inf", "+inf"]).await, int(0), "{}", context);
            assert_eq!(c.call(&["ZRANGEBYSCORE", "z", "-inf", "+inf"]).await, bulks(&[]), "{}", context);
            assert_eq!(c.call(&["LTRIM", "l", "0", "0"]).await, ok(), "{}", context);
            assert_eq!(c.call(&["EXISTS", "l"]).await, int(0), "{}", context);
            assert_eq!(c.call(&["HINCRBY", "h", "f1", "2"]).await, int(2), "{}", context);
            assert_eq!(c.call(&["ZINCRBY", "z", "2", "m1"]).await, bulk("2"), "{}", context);
            assert_eq!(c.call(&["HLEN", "h"]).await, int(1), "{}", context);
            assert_eq!(c.call(&["ZCARD", "z"]).await, int(1), "{}", context);
            assert_eq!(c.call(&["TTL", "h"]).await, int(-1), "{}", context);
            assert_eq!(c.call(&["TTL", "z"]).await, int(-1), "{}", context);
            assert_eq!(c.call(&["UNLINK", "h", "z", "l"]).await, int(2), "{}", context);
        }
        // GETRANGE reads a string with an expiry time, and not one whose
        // time has passed.
        assert_eq!(c.call(&["SET", "s", "expiring", "PX", "1"]).await, ok(), "{:?}", kind);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(c.call(&["GETRANGE", "s", "0", "-1"]).await, bulk(""), "{:?}", kind);
        assert!(server.storage.check().unwrap().unwrap().is_clean(), "{:?}: the database is not consistent", kind);
        server.shut_down().await;
    }
}

/// Each command is counted under its own name in `INFO commandstats` and
/// on the metrics endpoint's source, `UNLINK` too although it runs as a
/// `DEL`, and a refused one is counted as failed.
#[tokio::test]
async fn each_command_has_its_own_statistics() {
    for (kind, format) in kinds_and_formats() {
        let server = start_with(kind, format, None, |_| {}).await;
        let mut c = server.connect().await;
        let context = format!("{:?}, format {}", kind, format);
        let commands: [&[&str]; 15] = [
            &["GETRANGE", "s", "0", "1"],
            &["LINDEX", "l", "0"],
            &["LTRIM", "l", "0", "1"],
            &["HINCRBY", "h", "f", "1"],
            &["HKEYS", "h"],
            &["HVALS", "h"],
            &["ZINCRBY", "z", "1", "m"],
            &["ZREVRANGE", "z", "0", "-1"],
            &["ZRANGEBYSCORE", "z", "0", "1"],
            &["ZREVRANGEBYSCORE", "z", "1", "0"],
            &["ZCOUNT", "z", "0", "1"],
            &["ZRANK", "z", "m"],
            &["XREVRANGE", "x", "+", "-"],
            &["UNLINK", "h"],
            &["UNLINK", "z", "nokey"],
        ];
        for command in commands {
            assert!(!matches!(c.call(command).await, Value::Error(_)), "{} {:?}", context, command);
        }
        assert!(matches!(c.call(&["SET", "s", "text"]).await, Value::Simple(_)), "{}", context);
        assert!(matches!(c.call(&["HINCRBY", "s", "f", "1"]).await, Value::Error(_)), "{}", context);
        let info = c.call(&["INFO", "commandstats"]).await.text();
        let stat = |name: &str| -> (u64, u64) {
            let line = info
                .lines()
                .find(|line| line.starts_with(&format!("cmdstat_{}:", name)))
                .unwrap_or_else(|| panic!("{}: no cmdstat_{} in {}", context, name, info));
            let field = |field: &str| -> u64 {
                let (_, rest) = line.split_once(&format!("{}=", field)).unwrap();
                rest.split(',').next().unwrap().parse().unwrap()
            };
            (field("calls"), field("failed_calls"))
        };
        for name in [
            "getrange", "lindex", "ltrim", "hkeys", "hvals", "zincrby", "zrevrange", "zrangebyscore", "zrevrangebyscore",
            "zcount", "zrank", "xrevrange",
        ] {
            assert_eq!(stat(name), (1, 0), "{} {}", context, name);
        }
        assert_eq!(stat("hincrby"), (2, 1), "{}", context);
        assert_eq!(stat("unlink"), (2, 0), "{}", context);
        assert!(!info.contains("cmdstat_del:"), "{}: UNLINK was counted as DEL in {}", context, info);
        server.shut_down().await;
    }
}
